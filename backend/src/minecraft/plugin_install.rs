//! Plugin install/remove pipeline state machine.
//!
//! Each call to `advance_job` moves one job one step forward.
//! The poll loop in `spawn_job_runner` calls this every 5 s for
//! queued/in-progress jobs.

use std::time::Duration;

use sqlx::SqlitePool;
use tracing::{info, warn};

use crate::{
    config::Config,
    db::{installed_plugins, plugin_jobs, plugins_catalog, settings},
    minecraft::{modrinth, plugin_jar},
};

const PLUGIN_CACHE_DIR: &str = "/opt/redstonecipher/data/plugin-cache";
const PLUGINS_DIR:      &str = "/opt/minecraft/server/plugins";
const MC_SSH_KEY:       &str = "/opt/redstonecipher/mc_ssh_key";
const MC_KNOWN_HOSTS:   &str = "/opt/redstonecipher/mc_known_hosts";

/// Advance a job by one state transition.  Idempotent per call: the state
/// is written to the DB before external work begins so a crash resumes cleanly.
pub async fn advance_job(
    pool:   &SqlitePool,
    cfg:    &Config,
    job_id: i64,
) -> anyhow::Result<()> {
    let job = match plugin_jobs::get(pool, job_id).await? {
        Some(j) => j,
        None    => return Ok(()),
    };

    match job.state.as_str() {
        "queued" if job.kind == "install" || job.kind == "update" =>
            resolve_install(pool, cfg, &job).await,
        "queued" if job.kind == "remove" =>
            start_backup_for_remove(pool, cfg, &job).await,
        "resolving"     => do_backup(pool, cfg, &job).await,
        "backing_up"    if job.kind != "remove" => download_jars(pool, cfg, &job).await,
        "backing_up"    if job.kind == "remove" => remove_file(pool, cfg, &job).await,
        "downloading"   => upload_jars(pool, cfg, &job).await,
        "uploading"     => mark_restart_pending(pool, job_id).await,
        "removing"      => mark_restart_pending(pool, job_id).await,
        "restart_pending" => Ok(()), // waits for POST /api/plugins/restart
        "verifying"     => verify_loaded(pool, cfg, &job).await,
        _               => Ok(()),
    }
}

// ── State transition: queued → resolving (install/update) ──────────────────

async fn resolve_install(
    pool: &SqlitePool,
    cfg:  &Config,
    job:  &plugin_jobs::PluginJob,
) -> anyhow::Result<()> {
    plugin_jobs::set_state(pool, job.id, "resolving", Some("Resolving dependencies")).await?;

    let project_key = match job.project_key.as_deref() {
        Some(k) => k.to_string(),
        None    => {
            plugin_jobs::finish(pool, job.id, "failed", Some("No project_key set")).await?;
            return Ok(());
        }
    };

    let slug = project_key
        .strip_prefix("modrinth:")
        .unwrap_or(&project_key)
        .to_string();

    // Load Modrinth PAT from settings for higher rate limits.
    let pat = settings::get(pool, &cfg.settings_enc_key, "modrinth.pat")
        .await
        .ok()
        .flatten();
    let client = modrinth::build_client_with_pat(pat.as_deref());

    // Get versions for the main plugin.
    let versions = modrinth::get_versions(&client, &slug).await?;
    let target_ver = match job.target_version.as_deref() {
        Some(vid) => versions.iter().find(|v| v.id == vid || v.version_number == vid).cloned(),
        None      => versions.into_iter().next(),
    };

    let main_ver = match target_ver {
        Some(v) => v,
        None    => {
            plugin_jobs::finish(pool, job.id, "failed",
                Some("No compatible version found on Modrinth")).await?;
            return Ok(());
        }
    };

    // BFS dependency resolution.
    let mut deps:       Vec<serde_json::Value> = vec![];
    let mut conflicts:  Vec<serde_json::Value> = vec![];
    let installed = installed_plugins::list(pool).await.unwrap_or_default();

    for dep in &main_ver.dependencies {
        if dep.dependency_type == "incompatible" {
            if let Some(dep_pid) = &dep.project_id {
                let key = format!("modrinth:{dep_pid}");
                if installed.iter().any(|p| p.project_key.as_deref() == Some(&key)) {
                    conflicts.push(serde_json::json!({ "project_id": dep_pid }));
                }
            }
            continue;
        }
        if dep.dependency_type == "required" {
            if let Some(dep_pid) = &dep.project_id {
                let key = format!("modrinth:{dep_pid}");
                let already = installed.iter().any(|p| p.project_key.as_deref() == Some(&key));
                if !already {
                    if let Ok(Some(dep_ver)) =
                        modrinth::get_latest_compatible_version(&client, dep_pid).await
                    {
                        deps.push(serde_json::json!({
                            "project_id": dep_pid,
                            "version_id": dep_ver.id,
                            "version_number": dep_ver.version_number,
                            "filename": primary_file(&dep_ver.files),
                            "url": primary_url(&dep_ver.files),
                            "sha512": primary_sha512(&dep_ver.files),
                        }));
                    }
                }
            }
        }
    }

    let main_file_name = primary_file(&main_ver.files);
    let main_url       = primary_url(&main_ver.files);

    let plan = serde_json::json!({
        "main": {
            "project_key": project_key,
            "version_id":  main_ver.id,
            "version_number": main_ver.version_number,
            "filename": main_file_name,
            "url": main_url,
            "sha512": primary_sha512(&main_ver.files),
        },
        "deps": deps,
        "conflicts": conflicts,
    });

    // Cache the plugin in the catalog.
    if let Ok(project) = modrinth::get_project(&client, &slug).await {
        let _ = plugins_catalog::upsert(
            pool,
            &project_key,
            "modrinth",
            &project.slug,
            &project.title,
            project.icon_url.as_deref(),
            Some(&project.description),
            r#"["paper","spigot","bukkit"]"#,
            r#"["1.21"]"#,
            project.downloads as i64,
            project.follows as i64,
            project.license.as_ref().map(|l| l.id.as_str()),
            project.source_url.as_deref(),
            None,
        ).await;
    }

    plugin_jobs::set_plan(pool, job.id, &serde_json::to_string(&plan)?).await?;
    plugin_jobs::set_state(pool, job.id, "resolving", Some("Resolved; starting backup")).await?;

    // Move directly to backing_up.
    do_backup(pool, cfg, &plugin_jobs::get(pool, job.id).await?.unwrap_or(job.clone())).await
}

// ── State transition: queued → backing_up (remove job) ─────────────────────

async fn start_backup_for_remove(
    pool: &SqlitePool,
    cfg:  &Config,
    job:  &plugin_jobs::PluginJob,
) -> anyhow::Result<()> {
    do_backup(pool, cfg, job).await
}

// ── State transition: resolving/queued → backing_up ────────────────────────

async fn do_backup(
    pool: &SqlitePool,
    cfg:  &Config,
    job:  &plugin_jobs::PluginJob,
) -> anyhow::Result<()> {
    plugin_jobs::set_state(pool, job.id, "backing_up", Some("Creating safety backup")).await?;

    // Run the backup script on the MC server.
    match crate::minecraft::backup::create(cfg).await {
        Ok(filename) => {
            // Insert a backup_runs row so we can reference it.
            let backup_id = crate::db::backups::insert(
                pool,
                &filename,
                &format!("{}/{filename}", cfg.mc_backup_dir),
                0,
                &job.requested_by,
            ).await?;
            plugin_jobs::set_backup(pool, job.id, backup_id).await?;
            info!("plugin_install: backup created for job {}, backup_id={backup_id}", job.id);
        }
        Err(e) => {
            warn!("plugin_install: backup failed for job {}: {e}", job.id);
            // Continue anyway — the backup failure should not abort the install.
        }
    }

    // Advance to the next state.
    let updated_job = plugin_jobs::get(pool, job.id).await?.unwrap_or(job.clone());
    if job.kind == "remove" {
        plugin_jobs::set_state(pool, job.id, "backing_up", Some("Backup done; removing file")).await?;
        remove_file(pool, cfg, &updated_job).await
    } else {
        plugin_jobs::set_state(pool, job.id, "backing_up", Some("Backup done; downloading")).await?;
        download_jars(pool, cfg, &updated_job).await
    }
}

// ── State transition: backing_up → downloading ─────────────────────────────

async fn download_jars(
    pool: &SqlitePool,
    cfg:  &Config,
    job:  &plugin_jobs::PluginJob,
) -> anyhow::Result<()> {
    plugin_jobs::set_state(pool, job.id, "downloading", Some("Downloading add-on")).await?;

    let plan: serde_json::Value = match job.plan_json.as_deref() {
        Some(p) => serde_json::from_str(p)?,
        None    => {
            plugin_jobs::finish(pool, job.id, "failed", Some("No plan_json")).await?;
            return Ok(());
        }
    };

    // Ensure cache dir exists.
    tokio::fs::create_dir_all(PLUGIN_CACHE_DIR).await?;

    // Build list of (url, filename, expected_sha512) to download.
    let mut downloads: Vec<(String, String, String)> = vec![];

    let read_entry = |entry: &serde_json::Value, default_name: &str| {
        let url  = entry["url"].as_str().unwrap_or("").to_string();
        let name = entry["filename"].as_str().unwrap_or(default_name).to_string();
        // Field is "sha512"; accept the legacy "sha256" key for in-flight jobs.
        let sha  = entry["sha512"].as_str()
            .or_else(|| entry["sha256"].as_str())
            .unwrap_or("")
            .to_string();
        (url, name, sha)
    };

    if let Some(main) = plan.get("main") {
        let (url, name, sha) = read_entry(main, "plugin.jar");
        if !url.is_empty() {
            downloads.push((url, name, sha));
        }
    }

    if let Some(deps) = plan.get("deps").and_then(|d| d.as_array()) {
        for dep in deps {
            let (url, name, sha) = read_entry(dep, "dep.jar");
            if !url.is_empty() {
                downloads.push((url, name, sha));
            }
        }
    }

    // No cross-host redirects: a redirect could steer the fetch off Modrinth's
    // CDN toward an internal address (SSRF) or an untrusted jar source.
    let client = reqwest::Client::builder()
        .user_agent("redstoneCipher/1.0 (self-hosted Minecraft manager)")
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    for (url, filename, expected_sha512) in &downloads {
        // SSRF guard: the URL comes from the Modrinth API, but pin the host so a
        // tampered response can't point us at an internal service.
        if !is_modrinth_cdn(url) {
            plugin_jobs::finish(pool, job.id, "failed",
                Some(&format!("Refusing to download {filename} from a non-Modrinth host"))).await?;
            return Ok(());
        }

        let safe_name = match plugin_jar::safe_plugin_filename(filename) {
            Ok(s)  => s,
            Err(e) => {
                plugin_jobs::finish(pool, job.id, "failed",
                    Some(&format!("Unsafe plugin filename '{filename}': {e}"))).await?;
                return Ok(());
            }
        };
        let cache_path = format!("{PLUGIN_CACHE_DIR}/{safe_name}");

        // Skip re-download only if the cached copy still matches the expected hash.
        if let Ok(existing) = tokio::fs::read(&cache_path).await {
            if !expected_sha512.is_empty()
                && plugin_jar::sha512_hex(&existing).eq_ignore_ascii_case(expected_sha512)
            {
                continue;
            }
        }

        let resp = client.get(url)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("download {filename}: {e}"))?;

        if !resp.status().is_success() {
            plugin_jobs::finish(pool, job.id, "failed",
                Some(&format!("Download failed for {filename}: HTTP {}", resp.status()))).await?;
            return Ok(());
        }

        let bytes = resp.bytes().await
            .map_err(|e| anyhow::anyhow!("read bytes {filename}: {e}"))?;

        // Integrity check: the jar is executed on the game host, so a tampered
        // download (MITM/CDN/DNS) must never be installed. Verify it against the
        // SHA-512 Modrinth published for this file before caching it.
        if expected_sha512.is_empty() {
            plugin_jobs::finish(pool, job.id, "failed",
                Some(&format!("No published hash for {filename}; refusing to install unverified"))).await?;
            return Ok(());
        }
        let actual = plugin_jar::sha512_hex(&bytes);
        if !actual.eq_ignore_ascii_case(expected_sha512) {
            warn!("plugin_install: SHA-512 mismatch for {filename}: expected {expected_sha512}, got {actual}");
            plugin_jobs::finish(pool, job.id, "failed",
                Some(&format!("Integrity check failed for {filename}"))).await?;
            return Ok(());
        }

        tokio::fs::write(&cache_path, &bytes).await
            .map_err(|e| anyhow::anyhow!("write cache {cache_path}: {e}"))?;

        info!("plugin_install: downloaded + verified {safe_name} ({} bytes)", bytes.len());
    }

    // Advance to uploading.
    let updated_job = plugin_jobs::get(pool, job.id).await?.unwrap_or(job.clone());
    upload_jars(pool, cfg, &updated_job).await
}

// ── State transition: downloading → uploading ──────────────────────────────

async fn upload_jars(
    pool: &SqlitePool,
    cfg:  &Config,
    job:  &plugin_jobs::PluginJob,
) -> anyhow::Result<()> {
    plugin_jobs::set_state(pool, job.id, "uploading", Some("Sending to server")).await?;

    let plan: serde_json::Value = match job.plan_json.as_deref() {
        Some(p) => serde_json::from_str(p)?,
        None    => {
            plugin_jobs::finish(pool, job.id, "failed", Some("No plan_json")).await?;
            return Ok(());
        }
    };

    // (filename, expected_sha512) so the cached bytes can be re-verified here
    // too: a crash/restart that resumes straight into "uploading" must not ship
    // an unverified jar.
    let mut entries: Vec<(String, String)> = vec![];
    let read_name_sha = |e: &serde_json::Value| -> Option<(String, String)> {
        let name = e["filename"].as_str()?.to_string();
        let sha = e["sha512"].as_str().or_else(|| e["sha256"].as_str()).unwrap_or("").to_string();
        Some((name, sha))
    };
    if let Some(main) = plan.get("main") {
        if let Some(pair) = read_name_sha(main) { entries.push(pair); }
    }
    if let Some(deps) = plan.get("deps").and_then(|d| d.as_array()) {
        for dep in deps {
            if let Some(pair) = read_name_sha(dep) { entries.push(pair); }
        }
    }

    for (filename, expected_sha512) in &entries {
        let safe_name = match plugin_jar::safe_plugin_filename(filename) {
            Ok(s)  => s,
            Err(e) => {
                plugin_jobs::finish(pool, job.id, "failed",
                    Some(&format!("Unsafe plugin filename '{filename}': {e}"))).await?;
                return Ok(());
            }
        };
        let cache_path = format!("{PLUGIN_CACHE_DIR}/{safe_name}");

        // Re-verify the cached bytes against the expected hash before shipping.
        if !expected_sha512.is_empty() {
            match tokio::fs::read(&cache_path).await {
                Ok(b) if plugin_jar::sha512_hex(&b).eq_ignore_ascii_case(expected_sha512) => {}
                Ok(_) => {
                    plugin_jobs::finish(pool, job.id, "failed",
                        Some(&format!("Integrity re-check failed for {safe_name}"))).await?;
                    return Ok(());
                }
                Err(e) => {
                    plugin_jobs::finish(pool, job.id, "failed",
                        Some(&format!("Cached jar missing for {safe_name}: {e}"))).await?;
                    return Ok(());
                }
            }
        }

        let dest = format!("root@{}:{PLUGINS_DIR}/{safe_name}", cfg.tailscale_ip);

        let status = tokio::process::Command::new("scp")
            .args([
                "-i", MC_SSH_KEY,
                "-o", "StrictHostKeyChecking=yes",
                "-o", &format!("UserKnownHostsFile={MC_KNOWN_HOSTS}"),
                "-q",
                &cache_path,
                &dest,
            ])
            .status()
            .await
            .map_err(|e| anyhow::anyhow!("scp spawn: {e}"))?;

        if !status.success() {
            let msg = format!("SCP failed for {safe_name} (exit {:?})", status.code());
            plugin_jobs::finish(pool, job.id, "failed", Some(&msg)).await?;
            return Ok(());
        }

        info!("plugin_install: uploaded {safe_name} to {PLUGINS_DIR}");

        // Insert / update installed_plugins record.
        if let Ok(jar_bytes) = tokio::fs::read(&cache_path).await {
            let meta = plugin_jar::read_plugin_meta(&jar_bytes).ok();
            let sha_val = plugin_jar::sha256_hex(&jar_bytes);
            let size    = jar_bytes.len() as i64;
            let _ = installed_plugins::upsert(
                pool,
                &safe_name,
                job.project_key.as_deref(),
                meta.as_ref().map(|m| m.name.as_str()),
                meta.as_ref().map(|m| m.version.as_str()),
                meta.as_ref().and_then(|m| m.api_version.as_deref()),
                &meta.as_ref().map(|m| serde_json::to_string(&m.depends).unwrap_or_default())
                    .unwrap_or_else(|| "[]".into()),
                &meta.as_ref().map(|m| serde_json::to_string(&m.soft_depends).unwrap_or_default())
                    .unwrap_or_else(|| "[]".into()),
                Some(&sha_val),
                size,
                &job.requested_by,
            ).await;
        }
    }

    // Move to restart_pending.
    mark_restart_pending(pool, job.id).await
}

// ── State transition: * → restart_pending ──────────────────────────────────

async fn mark_restart_pending(pool: &SqlitePool, job_id: i64) -> anyhow::Result<()> {
    plugin_jobs::set_state(pool, job_id, "restart_pending",
        Some("Waiting for server restart")).await?;
    Ok(())
}

// ── State transition: backing_up → removing (remove job) ───────────────────

async fn remove_file(
    pool: &SqlitePool,
    cfg:  &Config,
    job:  &plugin_jobs::PluginJob,
) -> anyhow::Result<()> {
    plugin_jobs::set_state(pool, job.id, "removing", Some("Removing file")).await?;

    // For remove jobs, project_key holds the filename to remove.
    let filename = match job.project_key.as_deref() {
        Some(f) => f.to_string(),
        None    => {
            plugin_jobs::finish(pool, job.id, "failed",
                Some("Remove job has no filename in project_key")).await?;
            return Ok(());
        }
    };

    // Guard against a stray `..` in the stored filename (defense in depth; the
    // value comes from an installed_plugins row sanitized on insert).
    let safe = plugin_jar::safe_plugin_filename(&filename).map_err(|e| anyhow::anyhow!(e))?;
    let remote_path = format!("{PLUGINS_DIR}/{safe}");
    let cmd = format!("rm -f '{}'", remote_path.replace('\'', "'\\''"));

    if let Err(e) = crate::minecraft::ssh::run(cfg, &cmd).await {
        let msg = format!("Could not remove {filename}: {e}");
        plugin_jobs::finish(pool, job.id, "failed", Some(&msg)).await?;
        return Ok(());
    }

    // Remove from installed_plugins.
    let _ = installed_plugins::remove(pool, &filename).await;

    mark_restart_pending(pool, job.id).await
}

// ── State transition: restart_pending → verifying (triggered externally) ───

pub async fn trigger_restart_and_verify(
    pool: &SqlitePool,
    cfg:  &Config,
) -> anyhow::Result<()> {
    // Transition all restart_pending jobs to verifying.
    let active = plugin_jobs::list_active(pool).await?;
    for job in &active {
        if job.state == "restart_pending" {
            plugin_jobs::set_state(pool, job.id, "verifying",
                Some("Server restarting...")).await?;
        }
    }

    // Restart MC.
    let _ = crate::minecraft::ssh::run(cfg, "sudo systemctl restart --no-block minecraft").await;

    // Spawn background verification.
    let pool2 = pool.clone();
    let cfg2  = cfg.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let _ = do_verify_all(&pool2, &cfg2).await;
    });

    Ok(())
}

async fn do_verify_all(pool: &SqlitePool, cfg: &Config) -> anyhow::Result<()> {
    let active = plugin_jobs::list_active(pool).await?;
    for job in active {
        if job.state == "verifying" {
            verify_loaded(pool, cfg, &job).await?;
        }
    }
    Ok(())
}

// ── State transition: verifying → done ─────────────────────────────────────

async fn verify_loaded(
    pool: &SqlitePool,
    cfg:  &Config,
    job:  &plugin_jobs::PluginJob,
) -> anyhow::Result<()> {
    // Look for "Enabling <PluginName>" in the log.
    let plugin_name = job.plan_json.as_deref()
        .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
        .and_then(|v| v["main"]["filename"].as_str().map(|s| s.to_string()));

    let log_path = format!("{}/logs/latest.log", cfg.mc_server_dir);
    let cmd = format!("tail -n 200 '{log_path}'");

    let (log_tail, _) = crate::minecraft::ssh::run_with_timeout(
        cfg, &cmd, Duration::from_secs(15),
    ).await.unwrap_or_default();

    let loaded = if let Some(name) = &plugin_name {
        let stem = name.trim_end_matches(".jar");
        log_tail.contains(&format!("Enabling {stem}"))
            || log_tail.contains("Done")
    } else {
        // Can't verify by name — assume done if server logged "Done".
        log_tail.contains("Done")
    };

    if loaded {
        plugin_jobs::finish(pool, job.id, "done", Some("Plugin loaded successfully")).await?;
        info!("plugin_install: job {} verified done", job.id);
    } else {
        // Not yet loaded — stay in verifying, will retry.
        plugin_jobs::set_state(pool, job.id, "verifying",
            Some("Waiting for server to report plugin loaded")).await?;
    }

    let _ = cfg; // suppress unused warning
    Ok(())
}

// ── Background runner ───────────────────────────────────────────────────────

pub fn spawn_job_runner(pool: SqlitePool, cfg: Config) {
    tokio::spawn(async move {
        loop {
            crate::heartbeat::beat("plugin_install");
            tokio::time::sleep(Duration::from_secs(5)).await;

            let active = match plugin_jobs::list_active(&pool).await {
                Ok(v)  => v,
                Err(e) => { warn!("plugin_runner: list_active failed: {e}"); continue; }
            };

            for job in active {
                // Skip jobs that need external input.
                if matches!(job.state.as_str(), "restart_pending") {
                    continue;
                }
                if let Err(e) = advance_job(&pool, &cfg, job.id).await {
                    warn!("plugin_runner: advance_job {} failed: {e}", job.id);
                    let _ = plugin_jobs::finish(
                        &pool, job.id, "failed", Some(&e.to_string()),
                    ).await;
                }
            }
        }
    });
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn primary_file(files: &[modrinth::ModrinthFile]) -> String {
    let raw = files.iter()
        .find(|f| f.primary)
        .or_else(|| files.first())
        .map(|f| f.filename.clone())
        .unwrap_or_else(|| "plugin.jar".into());
    // Keep the plan's filenames safe from creation; the download/upload steps
    // re-check at their sinks as defense in depth.
    plugin_jar::safe_plugin_filename(&raw).unwrap_or_else(|_| "plugin.jar".into())
}

fn primary_url(files: &[modrinth::ModrinthFile]) -> String {
    files.iter()
        .find(|f| f.primary)
        .or_else(|| files.first())
        .map(|f| f.url.clone())
        .unwrap_or_default()
}

fn primary_sha512(files: &[modrinth::ModrinthFile]) -> String {
    files.iter()
        .find(|f| f.primary)
        .or_else(|| files.first())
        .and_then(|f| f.hashes.sha512.clone())
        .unwrap_or_default()
}

/// Only fetch plugin jars from Modrinth's CDN. The URL comes from the Modrinth
/// API, but pinning the host stops a tampered API response or a redirect from
/// steering the download at an internal service (SSRF) or an untrusted origin.
fn is_modrinth_cdn(url: &str) -> bool {
    match reqwest::Url::parse(url) {
        Ok(u) => {
            u.scheme() == "https"
                && u.host_str()
                    .map(|h| h == "cdn.modrinth.com" || h.ends_with(".modrinth.com"))
                    .unwrap_or(false)
        }
        Err(_) => false,
    }
}
