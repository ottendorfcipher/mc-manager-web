//! Input validation helpers shared across handlers.
//!
//! Centralising validation here means the rules are consistent and
//! changes to acceptable character sets / length limits propagate
//! everywhere automatically.

use crate::error::{AppError, Result};

// ── Minecraft username validation ─────────────────────────────────────────────
//
// Per Mojang's rules:
//   • 3–16 characters
//   • Only ASCII letters, digits, and underscores
//   • Cannot start with a digit (enforced by Mojang, we mirror it)
//
// We apply this wherever an IGN comes in as a path parameter or request body
// field so that shell-escaped MC console commands (`give {ign} …`,
// `@p[name={ign}]`) can never be injected.

/// Validate a Minecraft IGN.  Returns the (unchanged) IGN on success so
/// callers can chain: `let ign = validate_ign(&raw)?;`
pub fn validate_ign(ign: &str) -> Result<&str> {
    if ign.len() < 3 || ign.len() > 16 {
        return Err(AppError::BadRequest(
            "IGN must be 3–16 characters".into(),
        ));
    }
    if !ign.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(AppError::BadRequest(
            "IGN may only contain letters, digits, and underscores".into(),
        ));
    }
    Ok(ign)
}

/// Validate a player UUID: hex digits and dashes only (canonical dashed form or
/// the 32-char undashed form). Keeps a client-supplied UUID from carrying shell
/// metacharacters into the offline `give`/playerdata scripts.
pub fn validate_uuid(uuid: &str) -> Result<&str> {
    let u = uuid.trim();
    if u.is_empty() || u.len() > 36 {
        return Err(AppError::BadRequest("uuid must be 1–36 characters".into()));
    }
    if !u.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err(AppError::BadRequest(
            "uuid may only contain hex digits and dashes".into(),
        ));
    }
    Ok(u)
}

// ── Email validation ──────────────────────────────────────────────────────────

pub fn validate_email(email: &str) -> Result<&str> {
    // Basic structure check — full RFC 5322 parsing is overkill here;
    // Google OAuth already validates the email before we store it.
    if !email.contains('@') || email.len() > 254 || email.is_empty() {
        return Err(AppError::BadRequest("Invalid email address".into()));
    }
    Ok(email)
}

// ── Generic text field limits ─────────────────────────────────────────────────

/// Require a trimmed non-empty string within `max_chars`.
pub fn validate_text(value: &str, field: &str, max_chars: usize) -> Result<()> {
    if value.trim().is_empty() {
        return Err(AppError::BadRequest(format!("{field} must not be empty")));
    }
    if value.len() > max_chars {
        return Err(AppError::BadRequest(
            format!("{field} must be {max_chars} characters or fewer"),
        ));
    }
    Ok(())
}

// ── Minecraft item ID validation ──────────────────────────────────────────────
//
// Item IDs have the form `namespace:path` where namespace and path are
// lowercase alphanumeric + underscore + dash.  Crucially, no spaces or
// shell metacharacters.

pub fn validate_item_id(id: &str) -> Result<&str> {
    let id = id.trim();
    if id.is_empty() {
        return Err(AppError::BadRequest("item_id must not be empty".into()));
    }
    // Strip optional namespace prefix for validation of each segment.
    let check = id.strip_prefix("minecraft:").unwrap_or(id);
    if check.is_empty() {
        return Err(AppError::BadRequest("item_id must name an item".into()));
    }
    if !check.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' || c == '/') {
        return Err(AppError::BadRequest(
            "item_id contains invalid characters (expected lowercase letters, digits, _, -, /)".into(),
        ));
    }
    Ok(id)
}

// ── Bounty reward entries ─────────────────────────────────────────────────────
//
// A reward entry is `<item_id>` or `<item_id> <count>`, for example
// `minecraft:diamond 3`. The bounty runner places the item id directly into a
// `give <ign> <item_id> <count>` console command, so the id is held to the same
// character set as every other item id and the count to a single stack.

/// Largest count one reward entry may give (a full stack).
pub const MAX_REWARD_COUNT: u32 = 64;
/// Most reward entries one bounty board may carry.
pub const MAX_REWARD_ITEMS: usize = 16;

/// Validate one reward entry. Returns `(item_id, count)` on success; the count
/// is 1 when the entry does not give one.
pub fn validate_reward_item(entry: &str) -> Result<(&str, u32)> {
    let mut parts = entry.split_whitespace();
    let raw_id = parts
        .next()
        .ok_or_else(|| AppError::BadRequest("reward item must not be empty".into()))?;
    let item_id = validate_item_id(raw_id)?;
    let count = match parts.next() {
        None => 1,
        Some(raw) => raw
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=MAX_REWARD_COUNT).contains(n))
            .ok_or_else(|| {
                AppError::BadRequest(format!(
                    "reward count must be a whole number from 1 to {MAX_REWARD_COUNT}"
                ))
            })?,
    };
    if parts.next().is_some() {
        return Err(AppError::BadRequest(
            "reward item must be an item id, optionally followed by a count".into(),
        ));
    }
    Ok((item_id, count))
}

/// Validate a `reward_items_json` payload: a JSON array of at most
/// `MAX_REWARD_ITEMS` reward entries. An empty array (no reward) is allowed.
pub fn validate_reward_items_json(json: &str) -> Result<()> {
    let items: Vec<String> = serde_json::from_str(json).map_err(|_| {
        AppError::BadRequest("reward_items_json must be a JSON array of strings".into())
    })?;
    if items.len() > MAX_REWARD_ITEMS {
        return Err(AppError::BadRequest(format!(
            "a bounty board can carry at most {MAX_REWARD_ITEMS} reward items"
        )));
    }
    for item in &items {
        validate_reward_item(item)?;
    }
    Ok(())
}

// ── Minecraft gamerule validation ─────────────────────────────────────────────
//
// Gamerule names are camelCase ASCII alphanumerics (e.g. `doDaylightCycle`,
// `keepInventory`, `randomTickSpeed`).  Values are either a boolean
// (`true`/`false`) or an integer.  Validating both before they reach
// `gamerule <name> <value>` keeps unexpected tokens out of the console command
// (defence-in-depth on top of the SSH layer's quoting + newline stripping).

/// Validate a gamerule name.  Returns the (unchanged) name on success.
pub fn validate_gamerule_name(rule: &str) -> Result<&str> {
    if rule.is_empty() || rule.len() > 40 {
        return Err(AppError::BadRequest(
            "gamerule name must be 1–40 characters".into(),
        ));
    }
    if !rule.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(AppError::BadRequest(
            "gamerule name may only contain letters and digits".into(),
        ));
    }
    Ok(rule)
}

/// Validate a gamerule value: must be `true`, `false`, or an integer.
/// Returns the trimmed value on success.
pub fn validate_gamerule_value(value: &str) -> Result<&str> {
    let v = value.trim();
    if v == "true" || v == "false" || v.parse::<i64>().is_ok() {
        Ok(v)
    } else {
        Err(AppError::BadRequest(
            "gamerule value must be true, false, or an integer".into(),
        ))
    }
}

/// Validate (and normalise) a difficulty.  Accepts the four named levels or
/// their numeric `0–3` aliases; returns the canonical lowercase name.
pub fn validate_difficulty(value: &str) -> Result<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "peaceful" | "0" => Ok("peaceful"),
        "easy" | "1" => Ok("easy"),
        "normal" | "2" => Ok("normal"),
        "hard" | "3" => Ok("hard"),
        _ => Err(AppError::BadRequest(
            "difficulty must be peaceful, easy, normal, or hard".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ign_rules() {
        assert!(validate_ign("Steve_99").is_ok());
        assert!(validate_ign("ab").is_err()); // too short
        assert!(validate_ign("waaaaaaaaaaaaaaay_too_long").is_err());
        assert!(validate_ign("bad name").is_err()); // space
        assert!(validate_ign("inject;rm").is_err()); // metacharacter
    }

    #[test]
    fn uuid_rules() {
        assert!(validate_uuid("069a79f4-44e9-4726-a5be-fca90e38aaf5").is_ok());
        assert!(validate_uuid("069a79f444e94726a5befca90e38aaf5").is_ok());
        assert!(validate_uuid("").is_err());
        assert!(validate_uuid("'; rm -rf /").is_err()); // metacharacters
        assert!(validate_uuid("nothex").is_err());
    }

    #[test]
    fn gamerule_name_rules() {
        assert_eq!(validate_gamerule_name("keepInventory").unwrap(), "keepInventory");
        assert_eq!(validate_gamerule_name("randomTickSpeed").unwrap(), "randomTickSpeed");
        assert!(validate_gamerule_name("").is_err());
        assert!(validate_gamerule_name("do Fire Tick").is_err()); // space
        assert!(validate_gamerule_name("rule;say hi").is_err()); // metacharacter
        assert!(validate_gamerule_name(&"x".repeat(41)).is_err()); // too long
    }

    #[test]
    fn gamerule_value_rules() {
        assert_eq!(validate_gamerule_value("true").unwrap(), "true");
        assert_eq!(validate_gamerule_value("false").unwrap(), "false");
        assert_eq!(validate_gamerule_value(" 42 ").unwrap(), "42");
        assert_eq!(validate_gamerule_value("-3").unwrap(), "-3");
        assert!(validate_gamerule_value("maybe").is_err());
        assert!(validate_gamerule_value("3; op @a").is_err());
    }

    #[test]
    fn difficulty_rules() {
        assert_eq!(validate_difficulty("HARD").unwrap(), "hard");
        assert_eq!(validate_difficulty("2").unwrap(), "normal");
        assert_eq!(validate_difficulty(" peaceful ").unwrap(), "peaceful");
        assert!(validate_difficulty("nightmare").is_err());
        assert!(validate_difficulty("4").is_err());
    }

    #[test]
    fn item_id_rules() {
        assert_eq!(validate_item_id("minecraft:diamond").unwrap(), "minecraft:diamond");
        assert_eq!(validate_item_id("music_disc_cat").unwrap(), "music_disc_cat");
        assert!(validate_item_id("").is_err());
        assert!(validate_item_id("minecraft:").is_err()); // namespace with no item
        assert!(validate_item_id("other:diamond").is_err()); // unknown namespace
        assert!(validate_item_id("diamond[custom_name=x]").is_err()); // components
        assert!(validate_item_id("diamond;op").is_err()); // metacharacter
    }

    #[test]
    fn reward_item_rules() {
        assert_eq!(validate_reward_item("minecraft:diamond 3").unwrap(), ("minecraft:diamond", 3));
        assert_eq!(validate_reward_item("minecraft:diamond").unwrap(), ("minecraft:diamond", 1));
        assert_eq!(validate_reward_item("  golden_apple   64 ").unwrap(), ("golden_apple", 64));
        assert!(validate_reward_item("").is_err());
        assert!(validate_reward_item("   ").is_err());
        assert!(validate_reward_item("minecraft:diamond 0").is_err()); // below one
        assert!(validate_reward_item("minecraft:diamond 65").is_err()); // above a stack
        assert!(validate_reward_item("minecraft:diamond lots").is_err()); // not a number
        assert!(validate_reward_item("minecraft:diamond 3 extra").is_err()); // trailing token
        assert!(validate_reward_item("diamond{Enchantments:[]} 1").is_err()); // item data
        assert!(validate_reward_item("@a 1").is_err()); // selector in place of an id
    }

    #[test]
    fn reward_items_json_rules() {
        assert!(validate_reward_items_json(r#"["minecraft:diamond 3","golden_apple"]"#).is_ok());
        assert!(validate_reward_items_json("[]").is_ok()); // no reward is allowed
        assert!(validate_reward_items_json("not json").is_err());
        assert!(validate_reward_items_json(r#"{"item":"diamond"}"#).is_err()); // not an array
        assert!(validate_reward_items_json("[1,2]").is_err()); // not strings
        assert!(validate_reward_items_json(r#"["minecraft:diamond 3","bad id"]"#).is_err());

        let at_limit = serde_json::to_string(&vec!["minecraft:diamond 1"; MAX_REWARD_ITEMS]).unwrap();
        assert!(validate_reward_items_json(&at_limit).is_ok());
        let over_limit =
            serde_json::to_string(&vec!["minecraft:diamond 1"; MAX_REWARD_ITEMS + 1]).unwrap();
        assert!(validate_reward_items_json(&over_limit).is_err());
    }

    #[test]
    fn text_limits() {
        assert!(validate_text("hello", "field", 10).is_ok());
        assert!(validate_text("   ", "field", 10).is_err()); // blank
        assert!(validate_text(&"x".repeat(11), "field", 10).is_err()); // too long
    }
}
