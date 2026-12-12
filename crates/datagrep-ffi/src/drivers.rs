use std::ffi::c_char;
use std::sync::Arc;

use datagrep_core::CoreApi;
use serde_json::{json, Value};

use crate::ffi_util::{cstr, guard, guard_quiet, to_c_string};
use crate::runtime::runtime;

pub fn register_drivers(core: &CoreApi) {
    core.register_driver("sqlite", || {
        Arc::new(datagrep_drv_sqlite::SqliteDriver::new())
    });
    core.register_driver("postgres", || {
        Arc::new(datagrep_drv_postgres::PostgresDriver::new())
    });
    core.register_driver("redis", || Arc::new(datagrep_drv_redis::RedisDriver::new()));
    core.register_driver("mongodb", || {
        Arc::new(datagrep_drv_mongo::MongoDriver::new())
    });
    core.register_driver("mysql", || Arc::new(datagrep_drv_mysql::MySqlDriver::new()));
    core.register_driver("elasticsearch", || {
        Arc::new(datagrep_drv_elasticsearch::ElasticsearchDriver::new())
    });
    for manifest in datagrep_drv_sidecar::ENGINES {
        core.register_driver(manifest.id, || {
            Arc::new(datagrep_drv_sidecar::SidecarDriver::new(manifest))
        });
    }
}

pub fn driver_for(id: &str) -> Option<Arc<dyn datagrep_api::Driver>> {
    match id {
        "sqlite" => Some(Arc::new(datagrep_drv_sqlite::SqliteDriver::new())),
        "postgres" => Some(Arc::new(datagrep_drv_postgres::PostgresDriver::new())),
        "redis" => Some(Arc::new(datagrep_drv_redis::RedisDriver::new())),
        "mongodb" => Some(Arc::new(datagrep_drv_mongo::MongoDriver::new())),
        "mysql" => Some(Arc::new(datagrep_drv_mysql::MySqlDriver::new())),
        "elasticsearch" => Some(Arc::new(
            datagrep_drv_elasticsearch::ElasticsearchDriver::new(),
        )),
        other => datagrep_drv_sidecar::manifest(other).map(|m| {
            Arc::new(datagrep_drv_sidecar::SidecarDriver::new(m)) as Arc<dyn datagrep_api::Driver>
        }),
    }
}

// What the connection dialogs need to offer a native engine; sidecar engines come from their manifest.
struct NativeEngine {
    id: &'static str,
    display_name: &'static str,
    scheme: &'static str,
    aliases: &'static [&'static str],
    tls_scheme: Option<&'static str>,
    default_port: Option<u16>,
    file_based: bool,
    database_label: &'static str,
    database_placeholder: &'static str,
    example: &'static str,
}

// In picker order; sidecar engines follow.
static NATIVE: &[NativeEngine] = &[
    NativeEngine {
        id: "postgres",
        display_name: "PostgreSQL",
        scheme: "postgres://",
        aliases: &["postgresql://"],
        tls_scheme: None,
        default_port: Some(5432),
        file_based: false,
        database_label: "Database",
        database_placeholder: "mydb",
        example: "postgres://user@localhost:5432/mydb",
    },
    NativeEngine {
        id: "mysql",
        display_name: "MySQL",
        scheme: "mysql://",
        aliases: &["mariadb://"],
        tls_scheme: None,
        default_port: Some(3306),
        file_based: false,
        database_label: "Database",
        database_placeholder: "mydb",
        example: "mysql://user@localhost:3306/mydb",
    },
    NativeEngine {
        id: "sqlite",
        display_name: "SQLite",
        scheme: "sqlite://",
        aliases: &[],
        tls_scheme: None,
        default_port: None,
        file_based: true,
        database_label: "File",
        database_placeholder: if cfg!(target_os = "macos") {
            "/Users/me/data.db"
        } else {
            "/home/me/data.db"
        },
        example: if cfg!(target_os = "macos") {
            "sqlite:///Users/me/data.db"
        } else {
            "sqlite:///home/me/data.db"
        },
    },
    NativeEngine {
        id: "redis",
        display_name: "Redis",
        scheme: "redis://",
        aliases: &["rediss://"],
        tls_scheme: None,
        default_port: Some(6379),
        file_based: false,
        database_label: "Database index",
        database_placeholder: "0",
        example: "redis://localhost:6379/0",
    },
    NativeEngine {
        id: "mongodb",
        display_name: "MongoDB",
        scheme: "mongodb://",
        aliases: &["mongodb+srv://"],
        tls_scheme: None,
        default_port: Some(27017),
        file_based: false,
        database_label: "Database",
        database_placeholder: "mydb",
        example: "mongodb://localhost:27017/mydb",
    },
    NativeEngine {
        id: "elasticsearch",
        display_name: "Elasticsearch",
        scheme: "http://",
        aliases: &["elasticsearch://"],
        tls_scheme: Some("https://"),
        default_port: Some(9200),
        file_based: false,
        database_label: "Default index",
        database_placeholder: "optional",
        example: "http://localhost:9200",
    },
];

impl NativeEngine {
    fn schemes(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.scheme)
            .chain(self.aliases.iter().copied())
            .chain(self.tls_scheme)
    }
}

pub fn driver_for_url(url: &str) -> Option<(&'static str, Arc<dyn datagrep_api::Driver>)> {
    let id = if url == ":memory:" {
        "sqlite"
    } else if let Some(e) = NATIVE
        .iter()
        .find(|e| e.schemes().any(|s| url.starts_with(s)))
    {
        e.id
    } else {
        datagrep_drv_sidecar::manifest_for_url(url)?.id
    };
    Some((id, driver_for(id)?))
}

pub fn known_driver_ids() -> Vec<&'static str> {
    let sidecars = datagrep_drv_sidecar::ENGINES.iter().map(|m| m.id);
    NATIVE.iter().map(|e| e.id).chain(sidecars).collect()
}

// Every engine this build can open, in picker order, as the connection dialogs describe it.
pub fn engines_json() -> Value {
    let native = NATIVE.iter().map(|e| {
        json!({
            "id": e.id,
            "display_name": e.display_name,
            "origin": "native",
            "scheme": e.scheme,
            "aliases": e.aliases,
            "tls_scheme": e.tls_scheme,
            "default_port": e.default_port,
            "file_based": e.file_based,
            "database_label": e.database_label,
            "database_placeholder": e.database_placeholder,
            "example": e.example,
            "installed": true,
            "installable": false,
        })
    });
    let sidecars = datagrep_drv_sidecar::ENGINES.iter().map(|m| {
        let schemes: Vec<String> = m.url_schemes.iter().map(|s| format!("{s}://")).collect();
        json!({
            "id": m.id,
            "display_name": m.display_name,
            "origin": "sidecar",
            "scheme": schemes[0],
            "aliases": schemes[1..],
            // TLS is the URL's `?secure=true`, not a scheme of its own.
            "tls_scheme": null,
            "default_port": m.default_port,
            "file_based": false,
            "database_label": m.path_label,
            "database_placeholder": "",
            "example": format!("{}user@localhost:{}/{}", schemes[0], m.default_port, m.path_key),
            "installed": datagrep_drv_sidecar::is_installed(m),
            "installable": datagrep_drv_sidecar::installable(m),
        })
    });
    Value::Array(native.chain(sidecars).collect())
}

#[no_mangle]
pub extern "C" fn datagrep_engines_json() -> *mut c_char {
    guard_quiet(std::ptr::null_mut(), || {
        to_c_string(engines_json().to_string())
    })
}

/// # Safety
/// `engine` is NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_engine_install_json(
    engine: *const c_char,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    guard(
        err_out,
        std::ptr::null_mut(),
        "datagrep_engine_install_json",
        || {
            // SAFETY: NUL-terminated per the contract above.
            let id = unsafe { cstr(engine, "engine") }?;
            let manifest = datagrep_drv_sidecar::manifest(id)
                .ok_or_else(|| format!("`{id}` is not an engine that can be installed"))?;
            let path = runtime()?.block_on(datagrep_drv_sidecar::install(manifest))?;
            Ok(to_c_string(
                json!({ "id": manifest.id, "path": path.display().to_string() }).to_string(),
            ))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_id_constructs_and_every_scheme_maps() {
        for id in known_driver_ids() {
            assert!(driver_for(id).is_some(), "{id} should construct");
        }
        assert_eq!(driver_for_url(":memory:").map(|(i, _)| i), Some("sqlite"));
        assert_eq!(
            driver_for_url("sqlite:///tmp/x.db").map(|(i, _)| i),
            Some("sqlite")
        );
        assert_eq!(
            driver_for_url("postgres://u@h/db").map(|(i, _)| i),
            Some("postgres")
        );
        assert_eq!(
            driver_for_url("postgresql://u@h/db").map(|(i, _)| i),
            Some("postgres")
        );
        assert_eq!(
            driver_for_url("redis://localhost:6379/0").map(|(i, _)| i),
            Some("redis")
        );
        assert_eq!(
            driver_for_url("rediss://localhost:6379").map(|(i, _)| i),
            Some("redis")
        );
        assert_eq!(
            driver_for_url("mongodb://h/db").map(|(i, _)| i),
            Some("mongodb")
        );
        assert_eq!(
            driver_for_url("oracle://scott@h:1521/FREEPDB1").map(|(i, _)| i),
            Some("oracle")
        );
        assert_eq!(
            driver_for_url("clickhouse://default@h:9000/default").map(|(i, _)| i),
            Some("clickhouse")
        );
        assert_eq!(
            driver_for_url("cassandra://app@h:9042/shop").map(|(i, _)| i),
            Some("cassandra")
        );
        for url in [
            "neo4j://h/movies",
            "neo4j+s://h",
            "bolt://h:7687",
            "bolt+s://h",
        ] {
            assert_eq!(driver_for_url(url).map(|(i, _)| i), Some("neo4j"), "{url}");
        }
        assert_eq!(
            driver_for_url("etcd://h:2379/app%2F").map(|(i, _)| i),
            Some("etcd")
        );
        for url in [
            "elasticsearch://localhost:9200",
            "http://localhost:9200",
            "https://es.example.com:9243",
        ] {
            assert_eq!(
                driver_for_url(url).map(|(i, _)| i),
                Some("elasticsearch"),
                "{url}"
            );
            let (_, driver) = driver_for_url(url).expect("routed");
            assert!(driver.parse_url(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn every_listed_engine_routes_back_to_itself() {
        let raw = datagrep_engines_json();
        // SAFETY: just returned by the ABI, freed once below.
        let text = unsafe { std::ffi::CStr::from_ptr(raw) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::datagrep_string_free(raw) };
        let engines: Vec<Value> = serde_json::from_str(&text).unwrap();
        let ids: Vec<&str> = engines.iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids, known_driver_ids());
        for e in &engines {
            let id = e["id"].as_str().unwrap();
            let mut schemes = vec![e["scheme"].as_str().unwrap()];
            schemes.extend(
                e["aliases"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|a| a.as_str().unwrap()),
            );
            schemes.extend(e["tls_scheme"].as_str());
            for scheme in schemes {
                let url = format!("{scheme}x");
                assert_eq!(driver_for_url(&url).map(|(i, _)| i), Some(id), "{url}");
            }
            let example = e["example"].as_str().unwrap();
            assert_eq!(
                driver_for_url(example).map(|(i, _)| i),
                Some(id),
                "{example}"
            );
            assert!(
                e["display_name"].as_str().is_some_and(|n| !n.is_empty()),
                "{id}"
            );
        }
        for e in &engines {
            let native = e["origin"] == "native";
            assert!(e["installed"].is_boolean(), "{e}");
            assert!(e["installable"].is_boolean(), "{e}");
            if native {
                assert_eq!(e["installed"], true, "{e}");
                assert_eq!(e["installable"], false, "{e}");
            }
        }
        let clickhouse = engines.iter().find(|e| e["id"] == "clickhouse").unwrap();
        assert_eq!(clickhouse["origin"], "sidecar");
        assert_eq!(clickhouse["scheme"], "clickhouse://");
        assert_eq!(clickhouse["default_port"], 9000);
        assert_eq!(clickhouse["database_label"], "Database");
        assert_eq!(engines[0]["display_name"], "PostgreSQL");
    }

    #[test]
    fn installing_refuses_a_native_an_unknown_and_an_unpinned_engine() {
        let install = |id: &str| {
            let id = std::ffi::CString::new(id).unwrap();
            let mut err = std::ptr::null_mut();
            // SAFETY: a live CString and a local slot; the error is freed below.
            let out = unsafe { datagrep_engine_install_json(id.as_ptr(), &mut err) };
            assert!(out.is_null());
            let text = unsafe { std::ffi::CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned();
            unsafe { crate::datagrep_string_free(err) };
            text
        };
        assert!(install("postgres").contains("not an engine"));
        assert!(install("../oracle").contains("not an engine"));
        if option_env!("DATAGREP_ENGINE_PINS").is_none() {
            let err = install("oracle");
            assert!(
                err.contains("no download") || err.contains("Flatpak"),
                "{err}"
            );
        }
    }

    #[test]
    fn registration_constructs_nothing_and_lists_every_engine() {
        let rt = crate::runtime::runtime().expect("runtime");
        let _guard = rt.enter();
        let core = CoreApi::new();
        register_drivers(&core);
        let mut ids: Vec<String> = core.drivers().iter().map(|s| s.to_string()).collect();
        ids.sort();
        assert_eq!(
            ids,
            [
                "bigquery",
                "cassandra",
                "clickhouse",
                "elasticsearch",
                "etcd",
                "mongodb",
                "mysql",
                "neo4j",
                "oracle",
                "postgres",
                "redis",
                "snowflake",
                "sqlite",
                "trino"
            ]
        );
    }
}
