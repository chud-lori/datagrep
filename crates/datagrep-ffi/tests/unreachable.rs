use std::ffi::{c_char, CStr, CString};
use std::ptr;

use datagrep_ffi::profiles::datagrep_profiles_add_json;
use datagrep_ffi::{
    datagrep_core_free, datagrep_core_new, datagrep_query_free, datagrep_query_run,
    datagrep_query_status_json, datagrep_string_free,
};
use serde_json::Value;

unsafe fn take(ptr: *mut c_char) -> String {
    assert!(!ptr.is_null(), "the call returned NULL");
    let text = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    datagrep_string_free(ptr);
    text
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

#[test]
fn a_server_that_refuses_the_connection_is_named_with_its_address() {
    unsafe {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut err: *mut c_char = ptr::null_mut();
        let core = datagrep_core_new(
            c(&dir.path().join("p.db").display().to_string()).as_ptr(),
            &mut err,
        );
        assert!(!core.is_null());
        // Port 1 on loopback refuses at once, so the connect step fails without waiting.
        assert!(datagrep_profiles_add_json(
            core,
            c("nowhere").as_ptr(),
            c("postgres://x@127.0.0.1:1/db").as_ptr(),
            ptr::null(),
            &mut err
        ));

        let q = datagrep_query_run(
            core,
            c("nowhere").as_ptr(),
            c("select 1").as_ptr(),
            &mut err,
        );
        assert!(!q.is_null(), "run refused: {}", take(err));
        let mut status = Value::Null;
        for _ in 0..1000 {
            status = serde_json::from_str(&take(datagrep_query_status_json(q, &mut err))).unwrap();
            if status["state"] == "failed" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        datagrep_query_free(q);
        datagrep_core_free(core);

        assert_eq!(status["state"], "failed", "{status}");
        assert_eq!(status["connecting"], false, "{status}");
        let error = status["error"].as_str().unwrap_or_default();
        assert!(
            error.starts_with("connect failed: `nowhere` at 127.0.0.1:1: "),
            "{error}"
        );
        assert!(error.ends_with("Check the network or VPN."), "{error}");
    }
}
