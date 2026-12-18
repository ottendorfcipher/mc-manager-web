use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{
    auth::middleware::AuthUser,
    db::{audit, world_gamerules},
    error::{AppError, Result},
    gcloud::instance,
    minecraft::ssh,
    minecraft::console::{self, WeatherKind},
    state::AppState,
};

#[derive(Debug, Serialize, TS)]
#[ts(export)]
pub struct ServerStatus {
    pub vm: instance::VmStatus,
    pub service: String,
}

pub async fn status(State(state): State<AppState>, _: AuthUser) -> Result<Json<ServerStatus>> {
    // Reach the Minecraft host and check whether the server is up. This works for
    // both a systemd-managed host (remote) and the bundled container, and no
    // longer depends on a cloud VM being present.
    let metrics = ssh::fetch_metrics(&state.config).await.ok();
    let (vm_status, service) = match &metrics {
        Some(m) if m.service_active => ("RUNNING", "active"),
        Some(_) => ("RUNNING", "inactive"),
        None => ("UNREACHABLE", "unknown"),
    };
    let vm = instance::VmStatus {
        status: vm_status.to_string(),
        external_ip: None,
        tailscale_ip: state.config.tailscale_ip.clone(),
    };
    Ok(Json(ServerStatus { vm, service: service.to_string() }))
}

/// POST /api/server/vm/:action  (start | stop | reset)
pub async fn vm_action(
    State(state): State<AppState>,
    actor: AuthUser,
    Path(action): Path<String>,
) -> Result<StatusCode> {
    // Each sub-action requires its own permission so a delegated role granted
    // only "start" cannot also stop or hard-reset the VM.
    let perm = match action.as_str() {
        "start" => "server.vm.start",
        "stop"  => "server.vm.stop",
        "reset" => "server.vm.reset",
        _ => return Err(AppError::BadRequest(format!("Unknown action: {action}"))),
    };
    crate::auth::middleware::require_perm(&actor, perm)?;
    match action.as_str() {
        "start" => instance::start(&state.config).await?,
        "stop" => instance::stop(&state.config).await?,
        "reset" => instance::reset(&state.config).await?,
        _ => unreachable!("action validated above"),
    }
    audit::log(&state.pool, &actor.audit_actor(), "vm_action", None, Some(&action)).await?;
    Ok(StatusCode::ACCEPTED)
}

/// POST /api/server/service/:action  (start | stop | restart)
pub async fn service_action(
    State(state): State<AppState>,
    actor: AuthUser,
    Path(action): Path<String>,
) -> Result<StatusCode> {
    // Per-action permission (restart requires the ability to start it back up).
    let perm = match action.as_str() {
        "start"   => "server.service.start",
        "stop"    => "server.service.stop",
        "restart" => "server.service.start",
        _ => return Err(AppError::BadRequest(format!("Unknown action: {action}"))),
    };
    crate::auth::middleware::require_perm(&actor, perm)?;
    ssh::run(&state.config, &format!("sudo systemctl {action} minecraft")).await?;
    audit::log(
        &state.pool,
        &actor.audit_actor(),
        "service_action",
        None,
        Some(&action),
    )
    .await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
pub struct ConsoleBody {
    pub command: String,
}

/// POST /api/console  — send any command to the Minecraft FIFO
pub async fn send_console(
    State(state): State<AppState>,
    actor: AuthUser,
    Json(body): Json<ConsoleBody>,
) -> Result<Json<serde_json::Value>> {
    // Raw console = arbitrary RCON, so require the dedicated console permission
    // rather than the coarse "can control the server" alias.
    crate::auth::middleware::require_perm(&actor, "server.console.write")?;
    // Cap the length so a malformed client can't push an unbounded payload.
    crate::validation::validate_text(&body.command, "command", 1024)?;
    let applied = console::send(&state.config, &body.command).await?;
    audit::log(
        &state.pool,
        &actor.audit_actor(),
        "console",
        None,
        Some(&body.command),
    )
    .await?;
    Ok(Json(serde_json::json!({ "applied": applied })))
}

#[derive(Deserialize)]
pub struct GameruleBody {
    pub value: String,
}

/// GET /api/world/gamerules — return cached gamerule values from DB.
pub async fn get_gamerules(
    State(state): State<AppState>,
    _: AuthUser,
) -> Result<Json<serde_json::Value>> {
    let entries = world_gamerules::get_all(&state.pool).await?;
    let map: serde_json::Map<String, serde_json::Value> = entries
        .into_iter()
        .map(|e| (e.rule, serde_json::Value::String(e.value)))
        .collect();
    Ok(Json(serde_json::Value::Object(map)))
}

/// POST /api/world/gamerule/:rule
pub async fn set_gamerule(
    State(state): State<AppState>,
    actor: AuthUser,
    Path(rule): Path<String>,
    Json(body): Json<GameruleBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.gamerule.set")?;
    // `difficulty` is a special case: MC uses `/difficulty <level>` not `/gamerule`.
    // Validate (and normalise) both the rule name and value before they reach
    // the console command, and persist the normalised forms.
    let (stored_rule, stored_value, applied) = if rule == "difficulty" {
        let level = crate::validation::validate_difficulty(&body.value)?;
        let applied = crate::minecraft::ssh::fifo_command(
            &state.config,
            &format!("difficulty {level}"),
        )
        .await?;
        ("difficulty".to_string(), level.to_string(), applied)
    } else {
        let name = crate::validation::validate_gamerule_name(&rule)?;
        let value = crate::validation::validate_gamerule_value(&body.value)?;
        let applied = console::set_gamerule(&state.config, name, value).await?;
        (name.to_string(), value.to_string(), applied)
    };
    // Persist so the UI can reflect the correct value on next load.
    let _ = world_gamerules::upsert(&state.pool, &stored_rule, &stored_value, &actor.email).await;
    Ok(Json(serde_json::json!({ "applied": applied })))
}

#[derive(Deserialize)]
pub struct TimeBody {
    pub ticks: u32,
}

/// POST /api/world/time
pub async fn set_time(
    State(state): State<AppState>,
    actor: AuthUser,
    Json(body): Json<TimeBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.time.set")?;
    let applied = console::set_time(&state.config, body.ticks).await?;
    Ok(Json(serde_json::json!({ "applied": applied })))
}

#[derive(Deserialize)]
pub struct WeatherBody {
    pub kind: WeatherKind,
}

/// POST /api/world/weather
pub async fn set_weather(
    State(state): State<AppState>,
    actor: AuthUser,
    Json(body): Json<WeatherBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.weather.set")?;
    let applied = console::set_weather(&state.config, body.kind).await?;
    Ok(Json(serde_json::json!({ "applied": applied })))
}

// ── Granular Minecraft server commands ────────────────────────────────────────────────
// Each command is gated by its own permission key, enabling fine-grained
// delegation without exposing raw console access.

#[derive(Deserialize)]
pub struct PlayerTargetBody {
    pub player: String,
    pub reason: Option<String>,
}

/// GET /api/server/whitelist  — list current whitelist entries from whitelist.json
#[derive(Debug, Serialize, TS, serde::Deserialize)]
#[ts(export)]
pub struct WhitelistEntry {
    pub uuid: String,
    pub name: String,
}

pub async fn list_whitelist(
    State(state): State<AppState>,
    actor: AuthUser,
) -> Result<Json<Vec<WhitelistEntry>>> {
    crate::auth::middleware::require_perm(&actor, "server.whitelist.manage")?;
    let (out, _) = ssh::run(
        &state.config,
        "cat /opt/minecraft/server/whitelist.json 2>/dev/null || echo '[]'",
    )
    .await?;
    let entries: Vec<WhitelistEntry> = serde_json::from_str(out.trim()).unwrap_or_default();
    Ok(Json(entries))
}

/// POST /api/server/whitelist/:action  (add | remove)
pub async fn whitelist_action(
    State(state): State<AppState>,
    actor: AuthUser,
    Path(action): Path<String>,
    Json(body): Json<PlayerTargetBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.whitelist.manage")?;
    let player = crate::validation::validate_ign(&body.player)?;
    let cmd = match action.as_str() {
        "add" => format!("whitelist add {player}"),
        "remove" => format!("whitelist remove {player}"),
        _ => {
            return Err(AppError::BadRequest(format!(
                "Unknown whitelist action: {action}"
            )))
        }
    };
    let applied = console::send(&state.config, &cmd).await?;
    audit::log(
        &state.pool,
        &actor.audit_actor(),
        "whitelist",
        Some(&body.player),
        Some(&action),
    )
    .await?;
    Ok(Json(
        serde_json::json!({ "applied": applied, "action": action, "player": body.player }),
    ))
}

/// POST /api/server/op/:action  (op | deop)
pub async fn op_action(
    State(state): State<AppState>,
    actor: AuthUser,
    Path(action): Path<String>,
    Json(body): Json<PlayerTargetBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.op.manage")?;
    let player = crate::validation::validate_ign(&body.player)?;
    let cmd = match action.as_str() {
        "op" => format!("op {player}"),
        "deop" => format!("deop {player}"),
        _ => return Err(AppError::BadRequest(format!("Unknown op action: {action}"))),
    };
    let applied = console::send(&state.config, &cmd).await?;
    audit::log(&state.pool, &actor.audit_actor(), &action, Some(&body.player), None).await?;
    Ok(Json(
        serde_json::json!({ "applied": applied, "action": action, "player": body.player }),
    ))
}

/// POST /api/server/kick
pub async fn kick_player(
    State(state): State<AppState>,
    actor: AuthUser,
    Json(body): Json<PlayerTargetBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.kick")?;
    let player = crate::validation::validate_ign(&body.player)?;
    if let Some(r) = body.reason.as_deref() {
        crate::validation::validate_text(r, "reason", 256)?;
    }
    let cmd = match body.reason.as_deref() {
        Some(r) => format!("kick {player} {r}"),
        None => format!("kick {player}"),
    };
    let applied = console::send(&state.config, &cmd).await?;
    audit::log(
        &state.pool,
        &actor.audit_actor(),
        "kick",
        Some(&body.player),
        body.reason.as_deref(),
    )
    .await?;
    Ok(Json(
        serde_json::json!({ "applied": applied, "player": body.player }),
    ))
}

/// POST /api/server/ban/:action  (ban | pardon)
pub async fn ban_action(
    State(state): State<AppState>,
    actor: AuthUser,
    Path(action): Path<String>,
    Json(body): Json<PlayerTargetBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.ban.manage")?;
    let player = crate::validation::validate_ign(&body.player)?;
    if let Some(r) = body.reason.as_deref() {
        crate::validation::validate_text(r, "reason", 256)?;
    }
    let cmd = match action.as_str() {
        "ban" => match body.reason.as_deref() {
            Some(r) => format!("ban {player} {r}"),
            None => format!("ban {player}"),
        },
        "pardon" => format!("pardon {player}"),
        _ => {
            return Err(AppError::BadRequest(format!(
                "Unknown ban action: {action}"
            )))
        }
    };
    let applied = console::send(&state.config, &cmd).await?;
    audit::log(
        &state.pool,
        &actor.audit_actor(),
        &action,
        Some(&body.player),
        body.reason.as_deref(),
    )
    .await?;
    Ok(Json(
        serde_json::json!({ "applied": applied, "action": action, "player": body.player }),
    ))
}

#[derive(Deserialize)]
pub struct AnnounceBody {
    pub message: String,
}

/// POST /api/server/announce  (/say)
pub async fn announce(
    State(state): State<AppState>,
    actor: AuthUser,
    Json(body): Json<AnnounceBody>,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.announce")?;
    crate::validation::validate_text(&body.message, "message", 512)?;
    let applied = console::send(&state.config, &format!("say {}", body.message)).await?;
    audit::log(
        &state.pool,
        &actor.audit_actor(),
        "announce",
        None,
        Some(&body.message),
    )
    .await?;
    Ok(Json(serde_json::json!({ "applied": applied })))
}

/// POST /api/server/save  (/save-all)
pub async fn save_world(
    State(state): State<AppState>,
    actor: AuthUser,
) -> Result<Json<serde_json::Value>> {
    crate::auth::middleware::require_perm(&actor, "server.save")?;
    let applied = console::send(&state.config, "save-all").await?;
    audit::log(&state.pool, &actor.audit_actor(), "save_world", None, None).await?;
    Ok(Json(serde_json::json!({ "applied": applied })))
}
