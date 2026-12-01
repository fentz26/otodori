//! "Report a problem": sends a report to Hook0, where a GitHub workflow files it as an issue.
//!
//! The token below is deliberately public. It is a Biscuit token attenuated to one Hook0
//! application and to the single action \`event:ingest\`: it can send reports and nothing else
//! (it can't read, list, change or delete anything). Hook0 caps the application at 100 events a
//! day, and the filing workflow merges duplicates and holds spam for review.

use std::time::Duration;

const API: &str = "https://app.hook0.com/api/v1/event/";
const APP_ID: &str = "d0dfc697-c1c1-4dcb-820f-6b716c6c5d60";
const INGEST_TOKEN: &str = "EoUCCpoBCgR0eXBlCg5zZXJ2aWNlX2FjY2VzcwoIdG9rZW5faWQKCmNyZWF0ZWRfYXQKD29yZ2FuaXphdGlvbl9pZBgDIgoKCAiACBIDGIEIIggKBggWEgIQASIZChcIgggSEioQ4d-L2dYVT666Cw3f4TK-nyINCgsIgwgSBiDWxbrYBiIZChcIhAgSEioQzA8FpgctRqqceiWnCB3K1RIkCAASILWFhX_8TF1VZiebGsFK-ddnbHK5BzGBJu91xifxc_HUGkBmQ_98mBRuESQjzlmL62lgIwXFBXLBWyqHvRGzUIhy7giFo9UyHYX-ry6_Cir8lrL8BCxgY-RBjdg4tIKkyAwDGuIBCngKDmFwcGxpY2F0aW9uX2lkCgZhY3Rpb24KAWEKDGV2ZW50OmluZ2VzdBgDMh8KHQoCCBsSFwiFCBISKhDQ38aXwcFNy4IPa3FsbF1gMioKKAoCCBsSCAiGCBIDCIcIGhgKCQoHSgUKAxiICAoFCgMIhwgKBBoCCAUSJAgAEiARI0MkTlgYmi2hqa64U7LGLHv0bXIPT9zy_c_lOidK6xpALC-MfmixpZP3zc-RpRGSN1TeSOaplpTpqGX_V_suV3ULR-z-vxDEWI8PDoptEree5a63hrfM8EpLI0ZegzVMCiIiCiDMi3S1KYXp4WVHAq7HpY1KqMXK6sy9HRGOordTk6zaLQ==";

pub struct Report {
    pub message: String,
    pub crash: Option<String>,
    pub diagnostics: String,
    pub install_id: String,
}

fn event_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut bytes = [0u8; 16];
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        h.write_usize(i);
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

/// A random, anonymous id for this installation (lets the filer group one person's reports).
pub fn new_install_id() -> String {
    event_id().replace('-', "")[..16].to_string()
}

pub fn send(r: &Report) -> Result<(), String> {
    let payload = serde_json::json!({
        "kind": if r.crash.is_some() { "crash" } else { "report" },
        "message": r.message.chars().take(4000).collect::<String>(),
        "crash": r.crash.as_deref().map(|c| c.chars().take(6000).collect::<String>()),
        "diagnostics": r.diagnostics,
        "os": std::env::consts::OS,
        "version": crate::update::VERSION,
        "install_id": r.install_id,
    });
    let now = chrono_like_now();
    let body = serde_json::json!({
        "application_id": APP_ID,
        "event_id": event_id(),
        "event_type": "otodori.report.submitted",
        "labels": { "kind": if r.crash.is_some() { "crash" } else { "report" } },
        "metadata": {},
        "occurred_at": now,
        "payload_content_type": "application/json",
        "payload": payload.to_string(),
    });
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build().into();
    agent
        .post(API)
        .header("Authorization", &format!("Bearer {INGEST_TOKEN}"))
        .header("User-Agent", "otodori-report")
        .send_json(&body)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// RFC 3339 UTC timestamp without pulling in a date crate.
fn chrono_like_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}
