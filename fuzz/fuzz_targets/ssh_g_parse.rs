#![no_main]

use libfuzzer_sys::fuzz_target;
use ra_ssh::parse_ssh_g_output;

fuzz_target!(|data: &[u8]| {
    if let Ok(raw) = std::str::from_utf8(data) {
        let mut lines = raw.lines();
        let dest = lines.next().unwrap_or("fuzz-host");
        let body: String = lines.collect::<Vec<_>>().join("\n");
        let parsed = parse_ssh_g_output(dest, &body);
        assert_eq!(parsed.destination, dest);
        assert!(!parsed.strict_host_key_checking.is_empty());
        assert!(!parsed.user.is_empty());
    }
});
