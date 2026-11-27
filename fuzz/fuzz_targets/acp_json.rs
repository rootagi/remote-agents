#![no_main]

use agent_client_protocol::{v1, v2};
use libfuzzer_sys::fuzz_target;
use ra_acp::{
    normalize_v1_permission_request, normalize_v1_session_update, normalize_v2_permission_request,
    normalize_v2_session_update, summarize_v1_capabilities, summarize_v2_capabilities,
};

fuzz_target!(|data: &[u8]| {
    if let Ok(raw) = std::str::from_utf8(data) {
        if let Ok(v1_notif) = serde_json::from_str::<v1::schema::SessionNotification>(raw) {
            let _ = normalize_v1_session_update(&v1_notif.update);
        }
        if let Ok(v2_notif) = serde_json::from_str::<v2::schema::UpdateSessionNotification>(raw) {
            let _ = normalize_v2_session_update(&v2_notif.update);
        }
        if let Ok(v1_perm) = serde_json::from_str::<v1::schema::RequestPermissionRequest>(raw) {
            let _ = normalize_v1_permission_request("fuzz-v1".into(), &v1_perm);
        }
        if let Ok(v2_perm) = serde_json::from_str::<v2::schema::RequestPermissionRequest>(raw) {
            let _ = normalize_v2_permission_request("fuzz-v2".into(), &v2_perm);
        }
        if let Ok(v1_init) = serde_json::from_str::<v1::schema::InitializeResponse>(raw) {
            let _ = summarize_v1_capabilities(&v1_init);
        }
        if let Ok(v2_init) = serde_json::from_str::<v2::schema::InitializeResponse>(raw) {
            let _ = summarize_v2_capabilities(&v2_init);
        }
    }
});
