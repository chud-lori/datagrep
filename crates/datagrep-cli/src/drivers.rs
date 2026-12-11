use std::sync::Arc;

use datagrep_core::CoreApi;

pub fn register_drivers(core: &CoreApi) {
    core.register_driver("sqlite", || {
        Arc::new(datagrep_drv_sqlite::SqliteDriver::new())
    });
    core.register_driver("postgres", || {
        Arc::new(datagrep_drv_postgres::PostgresDriver::new())
    });
    for manifest in datagrep_drv_sidecar::ENGINES {
        core.register_driver(manifest.id, || {
            Arc::new(datagrep_drv_sidecar::SidecarDriver::new(manifest))
        });
    }
}

pub fn known_driver_ids() -> Vec<&'static str> {
    let sidecars = datagrep_drv_sidecar::ENGINES.iter().map(|m| m.id);
    ["sqlite", "postgres"].into_iter().chain(sidecars).collect()
}

pub fn driver_for(id: &str) -> Option<Arc<dyn datagrep_api::Driver>> {
    match id {
        "sqlite" => Some(Arc::new(datagrep_drv_sqlite::SqliteDriver::new())),
        "postgres" => Some(Arc::new(datagrep_drv_postgres::PostgresDriver::new())),
        other => datagrep_drv_sidecar::manifest(other).map(|m| {
            Arc::new(datagrep_drv_sidecar::SidecarDriver::new(m)) as Arc<dyn datagrep_api::Driver>
        }),
    }
}

pub fn driver_for_url(url: &str) -> Option<(&'static str, Arc<dyn datagrep_api::Driver>)> {
    if url == ":memory:" || url.starts_with("sqlite://") {
        Some(("sqlite", driver_for("sqlite")?))
    } else if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        Some(("postgres", driver_for("postgres")?))
    } else {
        let manifest = datagrep_drv_sidecar::manifest_for_url(url)?;
        Some((manifest.id, driver_for(manifest.id)?))
    }
}

pub fn language_for_driver(id: &str) -> Option<datagrep_api::LanguageId> {
    match id {
        "sqlite" => Some(datagrep_api::LanguageId::Sql(
            datagrep_api::SqlDialect::Sqlite,
        )),
        "postgres" => Some(datagrep_api::LanguageId::Sql(
            datagrep_api::SqlDialect::Postgres,
        )),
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
        assert!(driver_for_url("mongodb://h/db").is_none());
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
        assert!(language_for_driver("redis").is_none());
    }
}
