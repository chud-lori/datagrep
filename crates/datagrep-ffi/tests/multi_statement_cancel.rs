use std::ffi::{c_char, CStr, CString};
use std::ptr;
use std::time::Duration;

use datagrep_ffi::profiles::datagrep_profiles_add_json;
use datagrep_ffi::{
    datagrep_core_free, datagrep_core_new, datagrep_query_cancel, datagrep_query_free,
    datagrep_query_run, datagrep_query_status_json, datagrep_string_free, DatagrepCore,
    DatagrepQuery,
};

unsafe fn take(ptr: *mut c_char) -> String {
    assert!(!ptr.is_null(), "the call returned NULL");
    let text = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    datagrep_string_free(ptr);
    text
}

unsafe fn status_when_settled(q: *mut DatagrepQuery) -> serde_json::Value {
    let mut err: *mut c_char = ptr::null_mut();
    for _ in 0..500 {
        let text = take(datagrep_query_status_json(q, &mut err));
        let value: serde_json::Value = serde_json::from_str(&text).expect("status is JSON");
        if value["total_known"] == serde_json::Value::Bool(true) {
            return value;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the query never stopped after cancel");
}

#[test]
fn cancel_stops_a_leading_statement_of_a_script() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profiles_path = CString::new(dir.path().join("profiles.db").display().to_string()).unwrap();
    let name = CString::new("local").unwrap();
    let url = CString::new(format!("sqlite://{}", dir.path().join("t.db").display())).unwrap();
    let options = CString::new(r#"{"safety":"silent"}"#).unwrap();
    // Runs forever without yielding a row, so only a cancel that reaches it can end the script.
    let script = CString::new(
        "with recursive c(x) as (select 1 union all select x + 1 from c) \
         select x from c where x < 0; select 1",
    )
    .unwrap();
    let mut err: *mut c_char = ptr::null_mut();

    // SAFETY: every pointer below is a live CString or the live core; each returned string is freed.
    unsafe {
        let core: *mut DatagrepCore = datagrep_core_new(profiles_path.as_ptr(), &mut err);
        assert!(!core.is_null());
        assert!(datagrep_profiles_add_json(
            core,
            name.as_ptr(),
            url.as_ptr(),
            options.as_ptr(),
            &mut err
        ));

        let q = datagrep_query_run(core, name.as_ptr(), script.as_ptr(), &mut err);
        assert!(!q.is_null());
        std::thread::sleep(Duration::from_millis(300));
        let mut outcome: *mut c_char = ptr::null_mut();
        datagrep_query_cancel(q, &mut outcome);
        take(outcome);

        let status = status_when_settled(q);
        assert_ne!(
            status["state"], "done",
            "the script ran on past the cancel: {status}"
        );
        datagrep_query_free(q);
        datagrep_core_free(core);
    }
}
