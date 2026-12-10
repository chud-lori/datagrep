use datagrep_drv_elasticsearch::{connection::is_read_request, console};

#[test]
fn read_only_mode_refuses_writes_dressed_as_reads() {
    for text in [
        "POST /myindex/_doc/_search\n{\"a\":1}",
        "POST /_all/_doc/_count\n{}",
        "POST /myindex/_search/extra/_update/1\n{}",
    ] {
        let req = console::parse(text, None, &[]).unwrap();
        assert!(!is_read_request(&req), "{text}");
    }
}

#[test]
fn paths_the_http_layer_would_rewrite_are_rejected_before_sending() {
    for text in [
        "POST /_search/../myindex/_delete_by_query\n{\"query\":{\"match_all\":{}}}",
        "POST /_count/../myindex/_doc/1\n{\"a\":true}",
        "POST /myindex/_delete_by_query#/_search\n{}",
        "POST /_search/./x\n{}",
        "POST /_search/%2e%2e/myindex/_delete_by_query\n{}",
        "POST /myindex%2F_delete_by_query\n{}",
        "POST /_search\\..\\myindex\n{}",
        "GET /_search/../myindex/_doc/1",
    ] {
        assert!(console::parse(text, None, &[]).is_err(), "{text}");
    }
}

#[test]
fn ordinary_reads_still_pass_read_only_mode() {
    for text in [
        "POST /_search\n{}",
        "POST /idx/_search\n{}",
        "POST /idx/_search/\n{}",
        "POST /_all/_search\n{}",
        "POST /logs-*,-logs-old/_count",
        "POST /idx/_validate/query\n{}",
        "POST /_search/scroll\n{}",
        "POST /idx/_explain/1\n{}",
        "POST /idx/_search?size=1\n{}",
        "GET /idx/_doc/1",
    ] {
        let req = console::parse(text, None, &[]).unwrap();
        assert!(is_read_request(&req), "{text}");
    }
}
