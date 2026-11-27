#![no_main]

use libfuzzer_sys::fuzz_target;
use ra_config::parse_registry_manifest;

fuzz_target!(|data: &[u8]| {
    if let Ok(raw) = std::str::from_utf8(data)
        && let Ok(agents) = parse_registry_manifest(raw)
    {
        for agent in agents {
            let _ = serde_json::to_string(&agent);
        }
    }
});
