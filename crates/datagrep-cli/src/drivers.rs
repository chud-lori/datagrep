use std::sync::Arc;

use datagrep_core::CoreApi;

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

// The same ids and schemes as datagrep-ffi, so a profile one writes the other opens.
const NATIVE: &[(&str, &[&str])] = &[
    ("postgres", &["postgres://", "postgresql://"]),
    ("mysql", &["mysql://", "mariadb://"]),
    ("sqlite", &["sqlite://"]),
    ("redis", &["redis://", "rediss://"]),
    ("mongodb", &["mongodb://", "mongodb+srv://"]),
    (
        "elasticsearch",
        &["http://", "elasticsearch://", "https://"],
    ),
];

pub fn known_driver_ids() -> Vec<&'static str> {
    let sidecars = datagrep_drv_sidecar::ENGINES.iter().map(|m| m.id);
    NATIVE.iter().map(|(id, _)| *id).chain(sidecars).collect()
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

pub fn driver_for_url(url: &str) -> Option<(&'static str, Arc<dyn datagrep_api::Driver>)> {
    let id = if url == ":memory:" {
        "sqlite"
    } else if let Some((id, _)) = NATIVE
        .iter()
        .find(|(_, schemes)| schemes.iter().any(|s| url.starts_with(s)))
    {
        id
    } else {
        datagrep_drv_sidecar::manifest_for_url(url)?.id
    };
    Some((id, driver_for(id)?))
}

pub fn language_for_driver(id: &str) -> Option<datagrep_api::LanguageId> {
    match id {
        "sqlite" => Some(datagrep_api::LanguageId::Sql(
            datagrep_api::SqlDialect::Sqlite,
        )),
        "postgres" => Some(datagrep_api::LanguageId::Sql(
            datagrep_api::SqlDialect::Postgres,
        )),
        "mysql" => Some(datagrep_api::LanguageId::Sql(
            datagrep_api::SqlDialect::Mysql,
        )),
        "redis" => Some(datagrep_api::LanguageId::RedisCli),
        "mongodb" => Some(datagrep_api::LanguageId::MongoShell),
        "elasticsearch" => Some(datagrep_api::LanguageId::EsDsl),
        other => datagrep_drv_sidecar::manifest(other).map(|m| m.language),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_for_url_detects_both_drivers() {
        assert_eq!(
            driver_for_url("sqlite:///tmp/x.db").map(|(id, _)| id),
            Some("sqlite")
        );
        assert_eq!(driver_for_url(":memory:").map(|(id, _)| id), Some("sqlite"));
        assert_eq!(
            driver_for_url("postgres://u@h/db").map(|(id, _)| id),
            Some("postgres")
        );
        assert_eq!(
            driver_for_url("postgresql://u@h/db").map(|(id, _)| id),
            Some("postgres")
        );
        for (url, id) in [
            ("mysql://u@h/db", "mysql"),
            ("mariadb://u@h/db", "mysql"),
            ("mongodb://h/db", "mongodb"),
            ("mongodb+srv://h/db", "mongodb"),
            ("redis://localhost:6379", "redis"),
            ("rediss://localhost:6379", "redis"),
            ("http://localhost:9200", "elasticsearch"),
            ("https://es.example.com", "elasticsearch"),
        ] {
            assert_eq!(driver_for_url(url).map(|(id, _)| id), Some(id), "{url}");
        }
        assert!(driver_for_url("gopher://h").is_none());
    }

    #[test]
    fn driver_for_and_language_for_driver_agree_with_known_driver_ids() {
        for id in known_driver_ids() {
            assert!(driver_for(id).is_some(), "{id} should construct");
            assert!(
                language_for_driver(id).is_some(),
                "{id} should have a language"
            );
        }
        assert!(driver_for("mongo").is_none());
        assert!(language_for_driver("mongo").is_none());
    }
}
