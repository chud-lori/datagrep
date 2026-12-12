// Runs against the BigQuery emulator with a dataset named sales: DATAGREP_BIGQUERY="host:port project" and
// DATAGREP_SIDECAR_DIR holding a build of the engine. Skipped when either is missing.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;

use datagrep_api::config::{ConfigValue, ConnectionConfig};
use datagrep_api::driver::FetchHint;
use datagrep_api::request::Request;
use datagrep_api::safety::{Requirement, SafetyLevel};
use datagrep_api::value::Value;
use datagrep_api::{DbError, Payload};
use datagrep_core::{CoreApi, Profile, ProfileId};
use datagrep_drv_sidecar::{SidecarDriver, BIGQUERY};

fn server() -> Option<(Vec<String>, std::path::PathBuf)> {
    let program = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .map(|d| std::path::Path::new(&d).join(BIGQUERY.program))
        .filter(|p| p.is_file());
    let spec: Vec<String> = std::env::var("DATAGREP_BIGQUERY")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    match program {
        Some(program) if spec.len() == 2 => Some((spec, program)),
        _ => {
            eprintln!(
                "skipped: needs DATAGREP_BIGQUERY and a sidecar build in DATAGREP_SIDECAR_DIR"
            );
            None
        }
    }
}

// The emulator address reaches the engine through env(1), since the parent passes it no such variable.
fn core(spec: &[String], program: &std::path::Path) -> CoreApi {
    let core = CoreApi::new();
    let args: Vec<OsString> = vec![
        format!("BIGQUERY_EMULATOR_HOST={}", spec[0]).into(),
        program.into(),
    ];
    core.register_driver("bigquery", move || {
        Arc::new(SidecarDriver::with_program(
            &BIGQUERY,
            "/usr/bin/env",
            args.clone(),
        ))
    });
    core
}

async fn profile(core: &CoreApi, spec: &[String], safety: SafetyLevel) -> ProfileId {
    let mut values = BTreeMap::new();
    values.insert("project".into(), ConfigValue::Str(spec[1].clone()));
    values.insert("dataset".into(), ConfigValue::Str("sales".into()));
    core.add_profile_full(Profile {
        id: ProfileId(0),
        name: Arc::from("bigquery"),
        driver: Arc::from("bigquery"),
        config: ConnectionConfig {
            driver: Arc::from("bigquery"),
            values,
        },
        read_only: false,
        safety,
    })
    .await
}

async fn rows(core: &CoreApi, id: ProfileId, sql: &str) -> Vec<Vec<Value>> {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let mut cursor = lease.execute(Request::native(sql)).await.unwrap();
    let mut out = Vec::new();
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Rows(rows) = batch.payload {
            out.extend(rows);
        }
    }
    out
}

async fn refused(core: &CoreApi, id: ProfileId, stmts: &[String]) {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    for stmt in stmts {
        match lease.execute(Request::native(stmt.as_str())).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{stmt}")
            }
            other => panic!("{stmt} was not gated: {:?}", other.err()),
        }
    }
}

#[tokio::test]
async fn the_gate_holds_writes_and_other_datasets_and_the_table_is_untouched() {
    let Some((spec, program)) = server() else {
        return;
    };
    let core = core(&spec, &program);
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites).await;
    let table = format!("dg_gate_{}", std::process::id());
    let project = &spec[1];
    rows(
        &core,
        admin,
        &format!("CREATE TABLE sales.{table} (x INT64)"),
    )
    .await;

    refused(
        &core,
        guarded,
        &[
            format!("INSERT INTO {table} (x) VALUES (1)"),
            format!("DELETE FROM {table} WHERE TRUE"),
            format!("CREATE TABLE {table}_copy AS SELECT * FROM {table}"),
            format!("DECLARE n INT64; SET n = 1; INSERT INTO {table} (x) VALUES (n)"),
            format!("EXPORT DATA OPTIONS (uri = 'gs://b/x*.csv', format = 'CSV') AS SELECT * FROM {table}"),
            format!("SELECT count(*) FROM other.{table}"),
            format!("SELECT count(*) FROM `elsewhere.sales.{table}`"),
            format!("SELECT count(*) FROM `{project}.other.{table}`"),
            "SELECT table_name FROM other.INFORMATION_SCHEMA.TABLES".to_string(),
        ],
    )
    .await;
    let local = [
        format!("SELECT count(*) FROM {table}"),
        format!("SELECT count(*) FROM sales.{table}"),
        format!("SELECT count(*) FROM `{project}.sales.{table}`"),
    ];
    for read in &local {
        let got = rows(&core, guarded, read).await;
        assert_eq!(got, vec![vec![Value::I64(0)]], "{read}");
    }
    rows(&core, admin, &format!("DROP TABLE sales.{table}")).await;
}
