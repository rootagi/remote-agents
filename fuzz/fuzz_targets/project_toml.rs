#![no_main]

use libfuzzer_sys::fuzz_target;
use ra_config::{AppConfig, LocalContext, ProjectConfig};

fuzz_target!(|data: &[u8]| {
    if let Ok(raw) = std::str::from_utf8(data) {
        if let Ok(cfg) = toml::from_str::<AppConfig>(raw) {
            let _ = toml::to_string(&cfg);
        }
        if let Ok(proj) = toml::from_str::<ProjectConfig>(raw) {
            let _ = toml::to_string(&proj);
        }
        if let Ok(ctx) = toml::from_str::<LocalContext>(raw) {
            let _ = toml::to_string(&ctx);
        }
    }
});
