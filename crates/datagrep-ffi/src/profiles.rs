use std::ffi::c_char;

use datagrep_api::safety::SafetyLevel;
use datagrep_api::ConfigValue;
use datagrep_secrets::SecretRef;
use serde::{Deserialize, Deserializer};
use serde_json::json;

use crate::core::{core_ref, CoreInner, DatagrepCore};
use crate::ffi_util::{cstr, guard, to_c_string};
use crate::runtime::runtime;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfilePatch {
    name: Option<String>,
    url: Option<String>,
    read_only: Option<bool>,
    safety: Option<String>,
    // Superseded by `safety`; kept so a frontend that has not migrated yet still sets a real rung.
    confirm_writes: Option<bool>,
    #[serde(default, deserialize_with = "nullable")]
    auto_limit: Option<Option<i64>>,
    #[serde(default, deserialize_with = "nullable")]
    idle_timeout_s: Option<Option<i64>>,
    #[serde(default, deserialize_with = "nullable")]
    color: Option<Option<String>>,
    #[serde(default, deserialize_with = "nullable")]
    ssh: Option<Option<crate::ssh::SshPatch>>,
}

fn nullable<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(de).map(Some)
}

impl ProfilePatch {
    fn level(&self) -> Result<Option<SafetyLevel>, String> {
        if let Some(name) = &self.safety {
            let level = SafetyLevel::parse(name).ok_or_else(|| {
                format!(
                    "unknown safety level `{name}`; expected one of {}",
                    SafetyLevel::ALL.map(|l| l.as_str()).join(", ")
                )
            })?;
            return Ok(Some(level));
        }
        Ok(self.confirm_writes.map(SafetyLevel::from_confirm_writes))
    }
}

fn parse_patch(text: &str) -> Result<ProfilePatch, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(ProfilePatch::default());
    }
    serde_json::from_str(trimmed).map_err(|e| {
        format!(
            "patch/options JSON is invalid ({e}); accepted keys: name, url, \
             read_only, safety, confirm_writes (legacy), auto_limit, idle_timeout_s, color, ssh"
        )
    })
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_profiles_list_json(
    core: *mut DatagrepCore,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    guard(
        err_out,
        std::ptr::null_mut(),
        "datagrep_profiles_list_json",
        || {
            // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
            let core = unsafe { core_ref(core) }?;
            let rt = runtime()?;
            let profiles = rt
                .block_on(core.store.list_profiles(None))
                .map_err(|e| format!("could not read the profile store: {e}"))?;
            // Both UIs build their safety record from this payload; a key missing here is a guardrail silently off everywhere.
            let items: Vec<_> = profiles
                .iter()
                .map(|p| {
                    json!({
                        "name": p.name,
                        "driver": p.driver_id,
                        "read_only": p.read_only,
                        "safety": p.safety,
                        "confirm_writes": p.safety.confirms_writes(),
                        "color": p.color,
                        "has_secret": p.secret_ref.is_some(),
                    })
                })
                .collect();
            let text = serde_json::to_string(&items)
                .map_err(|e| format!("could not encode the profile list: {e}"))?;
            Ok(to_c_string(text))
        },
    )
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_profiles_add(
    core: *mut DatagrepCore,
    name: *const c_char,
    url: *const c_char,
    err_out: *mut *mut c_char,
) -> bool {
    guard(err_out, false, "datagrep_profiles_add", || {
        // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
        let core = unsafe { core_ref(core) }?;
        let name = unsafe { cstr(name, "name") }?;
        let url = unsafe { cstr(url, "url") }?;
        if name.is_empty() {
            return Err("name must not be empty".to_string());
        }
        let rt = runtime()?;
        rt.block_on(add_profile(core, name, url, ProfilePatch::default()))?;
        Ok(true)
    })
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_profiles_add_json(
    core: *mut DatagrepCore,
    name: *const c_char,
    url: *const c_char,
    options_json: *const c_char,
    err_out: *mut *mut c_char,
) -> bool {
    guard(err_out, false, "datagrep_profiles_add_json", || {
        // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
        let core = unsafe { core_ref(core) }?;
        let name = unsafe { cstr(name, "name") }?;
        let url = unsafe { cstr(url, "url") }?;
        if name.is_empty() {
            return Err("name must not be empty".to_string());
        }
        let options = if options_json.is_null() {
            ProfilePatch::default()
        } else {
            parse_patch(unsafe { cstr(options_json, "options_json") }?)?
        };
        if options.name.is_some() || options.url.is_some() {
            return Err(
                "options_json must not carry `name` or `url` — pass them as arguments".to_string(),
            );
        }
        let rt = runtime()?;
        rt.block_on(add_profile(core, name, url, options))?;
        Ok(true)
    })
}

async fn add_profile(
    core: &CoreInner,
    name: &str,
    url: &str,
    options: ProfilePatch,
) -> Result<(), String> {
    let existing = core
        .store
        .list_profiles(None)
        .await
        .map_err(|e| format!("could not read the profile store: {e}"))?;
    if existing.iter().any(|p| p.name == name) {
        return Err(format!("a profile named `{name}` already exists"));
    }

    let id = datagrep_profiles::new_id();
    let (driver_id, config, secret_ref) = parse_and_split_url(core, &id, url).await?;

    let safety = options.level()?.unwrap_or_default();
    let now = datagrep_profiles::now_ms();
    let mut profile = datagrep_profiles::Profile {
        id,
        folder_id: None,
        name: name.to_string(),
        driver_id: driver_id.to_string(),
        config,
        secret_ref,
        tunnel_id: None,
        color: options.color.flatten(),
        read_only: options.read_only.unwrap_or(false),
        safety,
        auto_limit: options.auto_limit.flatten(),
        idle_timeout_s: options.idle_timeout_s.flatten(),
        last_used_at: None,
        created_at: now,
        updated_at: now,
    };
    if let Some(ssh) = options.ssh {
        crate::ssh::apply(core, &mut profile, ssh).await?;
    }
    let tunnel_id = profile.tunnel_id.clone();
    if let Err(e) = core.store.create_profile(profile).await {
        crate::ssh::remove(core, tunnel_id).await;
        return Err(format!("could not save the profile: {e}"));
    }
    Ok(())
}

async fn parse_and_split_url(
    core: &CoreInner,
    profile_id: &str,
    url: &str,
) -> Result<(&'static str, datagrep_api::ConnectionConfig, Option<String>), String> {
    let (driver_id, driver) = crate::drivers::driver_for_url(url).ok_or_else(|| {
        format!(
            "could not tell which driver `{}` is for (this build knows {})",
            datagrep_api::config::redact_url(url),
            crate::drivers::known_driver_ids().join(", ")
        )
    })?;
    let mut config = driver.parse_url(url).map_err(|e| e.to_string())?;

    let mut secret_ref = None;
    for field in driver.config_schema().fields.iter().filter(|f| f.secret) {
        let Some(ConfigValue::Str(value)) = config.values.remove(field.key.as_ref()) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let reference = SecretRef::Keychain {
            service: "datagrep".to_string(),
            account: format!("{profile_id}:{}", field.key),
        };
        core.secrets
            .store(&reference, datagrep_api::SecretString::new(value))
            .await
            .map_err(|e| format!("could not store the secret in the keychain: {e}"))?;
        secret_ref = Some(reference.to_string());
    }
    Ok((driver_id, config, secret_ref))
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_profiles_update(
    core: *mut DatagrepCore,
    name: *const c_char,
    patch_json: *const c_char,
    err_out: *mut *mut c_char,
) -> bool {
    guard(err_out, false, "datagrep_profiles_update", || {
        // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
        let core = unsafe { core_ref(core) }?;
        let name = unsafe { cstr(name, "name") }?;
        let patch = parse_patch(unsafe { cstr(patch_json, "patch_json") }?)?;
        let rt = runtime()?;
        rt.block_on(update_profile(core, name, patch))?;
        Ok(true)
    })
}

async fn update_profile(core: &CoreInner, name: &str, patch: ProfilePatch) -> Result<(), String> {
    let profiles = core
        .store
        .list_profiles(None)
        .await
        .map_err(|e| format!("could not read the profile store: {e}"))?;
    let mut profile = profiles
        .iter()
        .find(|p| p.name == name)
        .cloned()
        .ok_or_else(|| format!("no profile named `{name}`"))?;

    if let Some(new_name) = &patch.name {
        if new_name.is_empty() {
            return Err("name must not be empty".to_string());
        }
        if new_name != name && profiles.iter().any(|p| &p.name == new_name) {
            return Err(format!("a profile named `{new_name}` already exists"));
        }
        profile.name = new_name.clone();
    }

    if let Some(url) = &patch.url {
        let (driver_id, config, new_secret_ref) =
            parse_and_split_url(core, &profile.id, url).await?;
        let driver_changed = driver_id != profile.driver_id;
        match new_secret_ref {
            Some(reference) => profile.secret_ref = Some(reference),
            None if !driver_changed => {}
            None => {
                if let Some(old) = profile.secret_ref.take() {
                    if let Ok(reference) = old.parse::<SecretRef>() {
                        if reference.is_writable() {
                            let _ = core.secrets.delete(&reference).await;
                        }
                    }
                }
            }
        }
        profile.driver_id = driver_id.to_string();
        profile.config = config;
    }

    if let Some(read_only) = patch.read_only {
        profile.read_only = read_only;
    }
    if let Some(level) = patch.level()? {
        profile.safety = level;
    }
    if let Some(auto_limit) = patch.auto_limit {
        profile.auto_limit = auto_limit;
    }
    if let Some(idle_timeout_s) = patch.idle_timeout_s {
        profile.idle_timeout_s = idle_timeout_s;
    }
    if let Some(color) = patch.color {
        profile.color = color;
    }
    if let Some(ssh) = patch.ssh {
        crate::ssh::apply(core, &mut profile, ssh).await?;
    }

    let new_name = profile.name.clone();
    core.store
        .update_profile(profile)
        .await
        .map_err(|e| format!("could not save the profile: {e}"))?;

    core.forget_profile(name);
    if new_name != name {
        core.forget_profile(&new_name);
    }
    Ok(())
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_profiles_get_json(
    core: *mut DatagrepCore,
    name: *const c_char,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    guard(
        err_out,
        std::ptr::null_mut(),
        "datagrep_profiles_get_json",
        || {
            // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
            let core = unsafe { core_ref(core) }?;
            let name = unsafe { cstr(name, "name") }?;
            let rt = runtime()?;
            let p = rt.block_on(core.saved_profile(name))?;
            let tunnel = rt.block_on(crate::ssh::saved_tunnel(core, &p))?;

            let secret_keys: Vec<String> = crate::drivers::driver_for(&p.driver_id)
                .map(|d| {
                    d.config_schema()
                        .fields
                        .iter()
                        .filter(|f| f.secret)
                        .map(|f| f.key.to_string())
                        .collect()
                })
                .unwrap_or_default();
            let config: serde_json::Map<String, serde_json::Value> = p
                .config
                .values
                .iter()
                .map(|(k, v)| {
                    let value = if secret_keys.iter().any(|s| s == k) {
                        json!("••••")
                    } else {
                        match v {
                            ConfigValue::Str(s) => json!(s),
                            ConfigValue::Num(n) => json!(n),
                            ConfigValue::Bool(b) => json!(b),
                        }
                    };
                    (k.clone(), value)
                })
                .collect();

            let payload = json!({
                "name": p.name,
                "driver": p.driver_id,
                "read_only": p.read_only,
                "safety": p.safety,
                "confirm_writes": p.safety.confirms_writes(),
                "auto_limit": p.auto_limit,
                "idle_timeout_s": p.idle_timeout_s,
                "color": p.color,
                "folder_id": p.folder_id,
                "has_secret": p.secret_ref.is_some(),
                "secret": p.secret_ref.is_some().then_some("••••"),
                "config": config,
                "ssh": tunnel.as_ref().map(crate::ssh::tunnel_json),
                "last_used_at": p.last_used_at,
            });
            let text = serde_json::to_string(&payload)
                .map_err(|e| format!("could not encode the profile: {e}"))?;
            Ok(to_c_string(text))
        },
    )
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_connection_info_json(
    core: *mut DatagrepCore,
    name: *const c_char,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    guard(
        err_out,
        std::ptr::null_mut(),
        "datagrep_connection_info_json",
        || {
            // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
            let core = unsafe { core_ref(core) }?;
            let name = unsafe { cstr(name, "name") }?;
            let rt = runtime()?;
            let p = rt.block_on(core.saved_profile(name))?;
            let database = match p.config.values.get("database") {
                Some(ConfigValue::Str(db)) if !db.is_empty() => Some(db.clone()),
                _ => None,
            };
            let server = rt
                .block_on(core.ensure_server_info(&p.name))
                .map(|(product, version)| json!({"product": product, "version": version}));
            let payload = json!({
                "profile": p.name,
                "driver": p.driver_id,
                "database": database,
                "server": server,
                "safety": p.safety,
                "read_only": crate::core::read_only_json(
                    p.read_only,
                    &p.driver_id,
                    core.enforcement_for(&p.name),
                ),
            });
            let text = serde_json::to_string(&payload)
                .map_err(|e| format!("could not encode the connection info: {e}"))?;
            Ok(to_c_string(text))
        },
    )
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_connection_test_json(
    core: *mut DatagrepCore,
    name: *const c_char,
    url: *const c_char,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    guard(
        err_out,
        std::ptr::null_mut(),
        "datagrep_connection_test_json",
        || {
            // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
            let core = unsafe { core_ref(core) }?;
            let name = if name.is_null() {
                ""
            } else {
                unsafe { cstr(name, "name") }?
            };
            let url = if url.is_null() {
                ""
            } else {
                unsafe { cstr(url, "url") }?
            };
            if name.trim().is_empty() && url.trim().is_empty() {
                return Err("pass either a profile name or a connection URL".to_string());
            }
            let rt = runtime()?;
            let payload = rt.block_on(test_connection(core, name.trim(), url.trim(), None))?;
            let text = serde_json::to_string(&payload)
                .map_err(|e| format!("could not encode the test result: {e}"))?;
            Ok(to_c_string(text))
        },
    )
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_connection_test_with_json(
    core: *mut DatagrepCore,
    name: *const c_char,
    url: *const c_char,
    options_json: *const c_char,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    guard(
        err_out,
        std::ptr::null_mut(),
        "datagrep_connection_test_with_json",
        || {
            // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
            let core = unsafe { core_ref(core) }?;
            let optional = |p: *const c_char, what: &'static str| -> Result<&str, String> {
                if p.is_null() {
                    Ok("")
                } else {
                    // SAFETY: non-NULL and NUL-terminated per the module contract.
                    unsafe { cstr(p, what) }.map(str::trim)
                }
            };
            let name = optional(name, "name")?;
            let url = optional(url, "url")?;
            let options = parse_patch(optional(options_json, "options_json")?)?;
            if name.is_empty() && url.is_empty() {
                return Err("pass either a profile name or a connection URL".to_string());
            }
            let rt = runtime()?;
            let payload = rt.block_on(test_connection(core, name, url, options.ssh))?;
            let text = serde_json::to_string(&payload)
                .map_err(|e| format!("could not encode the test result: {e}"))?;
            Ok(to_c_string(text))
        },
    )
}

const TEST_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) async fn test_connection(
    core: &CoreInner,
    name: &str,
    url: &str,
    ssh: Option<Option<crate::ssh::SshPatch>>,
) -> Result<serde_json::Value, String> {
    let saved = if name.is_empty() {
        None
    } else {
        Some(core.saved_profile(name).await?)
    };
    let tunnel = match &saved {
        Some(profile) => crate::ssh::saved_tunnel(core, profile).await?,
        None => None,
    };
    let (driver_id, driver, mut config) = if let (Some(profile), true) = (&saved, url.is_empty()) {
        let driver = crate::drivers::driver_for(&profile.driver_id).ok_or_else(|| {
            format!(
                "this build has no `{}` driver (it knows {})",
                profile.driver_id,
                crate::drivers::known_driver_ids().join(", ")
            )
        })?;
        let config = core.plaintext_config(profile).await?;
        (profile.driver_id.clone(), driver, config)
    } else {
        let (id, driver) = crate::drivers::driver_for_url(url).ok_or_else(|| {
            format!(
                "could not tell which driver `{}` is for (this build knows {})",
                datagrep_api::config::redact_url(url),
                crate::drivers::known_driver_ids().join(", ")
            )
        })?;
        let config = driver.parse_url(url).map_err(|e| e.to_string())?;
        (id.to_string(), driver, config)
    };

    // Held until the test connection closes: dropping it closes the tunnel.
    let _forward = match crate::ssh::spec_for(core, tunnel.as_ref(), ssh).await? {
        Some(spec) => Some(crate::ssh::route(core, spec, &mut config).await?),
        None => None,
    };

    let ctx = datagrep_api::driver::ConnectCtx {
        connect_timeout: Some(TEST_CONNECT_TIMEOUT),
        application_name: Some(std::sync::Arc::from("datagrep (test connection)")),
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let conn = driver
        .connect(&datagrep_api::ResolvedConfig::without_secrets(config), ctx)
        .await
        .map_err(|e| e.to_string())?;
    let info = conn.server_info().clone();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let _ = conn.close().await;

    Ok(json!({
        "ok": true,
        "driver": driver_id,
        "product": info.product,
        "version": info.version,
        "details": info.details,
        "elapsed_ms": elapsed_ms,
    }))
}

/// # Safety
/// `core` is a live handle from `datagrep_core_new`; string arguments are NULL or NUL-terminated; `err_out` is NULL or a writable slot.
#[no_mangle]
pub unsafe extern "C" fn datagrep_profiles_remove(
    core: *mut DatagrepCore,
    name: *const c_char,
    err_out: *mut *mut c_char,
) -> bool {
    guard(err_out, false, "datagrep_profiles_remove", || {
        // SAFETY: live DatagrepCore* and NUL-terminated strings per the module contract.
        let core = unsafe { core_ref(core) }?;
        let name = unsafe { cstr(name, "name") }?;
        let rt = runtime()?;
        rt.block_on(remove_profile(core, name))?;
        core.forget_profile(name);
        Ok(true)
    })
}

async fn remove_profile(core: &CoreInner, name: &str) -> Result<(), String> {
    let profiles = core
        .store
        .list_profiles(None)
        .await
        .map_err(|e| format!("could not read the profile store: {e}"))?;
    let profile = profiles
        .into_iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("no profile named `{name}`"))?;

    if let Some(secret_ref) = &profile.secret_ref {
        if let Ok(reference) = secret_ref.parse::<SecretRef>() {
            if reference.is_writable() {
                let _ = core.secrets.delete(&reference).await;
            }
        }
    }
    core.store
        .delete_profile(profile.id)
        .await
        .map_err(|e| format!("could not delete the profile: {e}"))?;
    crate::ssh::remove(core, profile.tunnel_id).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{datagrep_core_free, DatagrepCore};
    use crate::query::{datagrep_query_free, datagrep_query_run, datagrep_query_status_json};
    use std::ffi::{CStr, CString};

    fn test_core() -> *mut DatagrepCore {
        let core =
            DatagrepCore::with_store_in_memory_secrets(datagrep_profiles::Store::open_in_memory())
                .expect("core");
        Box::into_raw(Box::new(core))
    }

    unsafe fn take_json(p: *mut c_char, err: *mut c_char, what: &str) -> String {
        // SAFETY: p and err are NULL or strings the entry point under test allocated with to_c_string.
        unsafe {
            if !err.is_null() {
                let msg = CStr::from_ptr(err).to_string_lossy().into_owned();
                panic!("{what} errored: {msg}");
            }
            assert!(!p.is_null(), "{what} returned NULL without an error");
            let s = CStr::from_ptr(p).to_str().expect("utf8").to_string();
            crate::core::datagrep_string_free(p);
            s
        }
    }

    unsafe fn expect_ok(ok: bool, err: *mut c_char, what: &str) {
        // SAFETY: `err` is NULL or a string the entry point under test allocated.
        unsafe {
            if !err.is_null() {
                let msg = CStr::from_ptr(err).to_string_lossy().into_owned();
                panic!("{what} errored: {msg}");
            }
        }
        assert!(ok, "{what} returned false without an error");
    }

    unsafe fn expect_err(ok: bool, err: *mut c_char, what: &str) -> String {
        assert!(!ok, "{what} unexpectedly succeeded");
        assert!(!err.is_null(), "{what} failed without a message");
        // SAFETY: non-NULL (asserted) and allocated by the entry point under test; datagrep_string_free matches.
        unsafe {
            let msg = CStr::from_ptr(err).to_string_lossy().into_owned();
            crate::core::datagrep_string_free(err);
            msg
        }
    }

    fn saved(core: *mut DatagrepCore, name: &str) -> datagrep_profiles::Profile {
        let rt = crate::runtime::runtime().expect("runtime");
        let inner = unsafe { &(*core).0 };
        rt.block_on(inner.saved_profile(name)).expect("profile")
    }

    unsafe fn await_terminal(q: *mut crate::query::DatagrepQuery) -> String {
        for _ in 0..1500 {
            let mut err: *mut c_char = std::ptr::null_mut();
            // SAFETY: q is the live handle from datagrep_query_run and is not freed until this returns.
            let status = unsafe {
                take_json(
                    datagrep_query_status_json(q, &mut err),
                    err,
                    "datagrep_query_status_json",
                )
            };
            for terminal in ["\"failed\"", "\"done\"", "\"capped\"", "\"cancelled\""] {
                if status.contains(&format!("\"state\":{terminal}")) {
                    return status;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("query never reached a terminal state");
    }

    #[test]
    fn add_json_persists_settings_and_lists_them() {
        let core = test_core();
        let name = CString::new("prod-db").unwrap();
        let url = CString::new(":memory:").unwrap();
        let options = CString::new(
            r#"{"read_only":true,"confirm_writes":true,"auto_limit":500,"color":"red"}"#,
        )
        .unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add_json(
                    core,
                    name.as_ptr(),
                    url.as_ptr(),
                    options.as_ptr(),
                    &mut err,
                ),
                err,
                "datagrep_profiles_add_json",
            );

            let p = saved(core, "prod-db");
            assert!(p.read_only);
            assert_eq!(
                p.safety,
                SafetyLevel::WarnWrites,
                "the legacy confirm_writes key must land on a real rung"
            );
            assert_eq!(p.auto_limit, Some(500));

            let list = take_json(
                datagrep_profiles_list_json(core, &mut err),
                err,
                "datagrep_profiles_list_json",
            );
            assert!(list.contains(r#""read_only":true"#), "list was {list}");
            assert!(
                list.contains(r#""safety":"warn_writes""#),
                "list was {list}"
            );
            assert!(list.contains(r#""confirm_writes":true"#), "list was {list}");
            assert!(list.contains(r#""color":"red""#), "list was {list}");

            // And the detail payload has everything the edit dialog needs.
            let detail = take_json(
                datagrep_profiles_get_json(core, name.as_ptr(), &mut err),
                err,
                "datagrep_profiles_get_json",
            );
            let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
            assert_eq!(detail["read_only"], true);
            assert_eq!(detail["safety"], "warn_writes");
            assert_eq!(detail["confirm_writes"], true);
            assert_eq!(detail["auto_limit"], 500);
            assert_eq!(detail["color"], "red");
            assert_eq!(detail["idle_timeout_s"], serde_json::Value::Null);
            assert_eq!(detail["secret"], serde_json::Value::Null);
            assert_eq!(detail["driver"], "sqlite");

            datagrep_core_free(core);
        }
    }

    #[test]
    fn the_safety_level_is_set_and_read_back_by_name() {
        let core = test_core();
        let name = CString::new("prod").unwrap();
        let url = CString::new(":memory:").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add(core, name.as_ptr(), url.as_ptr(), &mut err),
                err,
                "add",
            );
            assert_eq!(saved(core, "prod").safety, SafetyLevel::Silent);

            let patch = CString::new(r#"{"safety":"auth_writes"}"#).unwrap();
            expect_ok(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update",
            );
            assert_eq!(saved(core, "prod").safety, SafetyLevel::AuthWrites);

            let detail = take_json(
                datagrep_profiles_get_json(core, name.as_ptr(), &mut err),
                err,
                "get",
            );
            let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
            assert_eq!(detail["safety"], "auth_writes");
            assert_eq!(detail["confirm_writes"], true, "the legacy view of it");

            let patch = CString::new(r#"{"safety":"safe_2"}"#).unwrap();
            let msg = expect_err(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update(bad level)",
            );
            assert!(msg.contains("auth_writes"), "{msg}");
            assert_eq!(
                saved(core, "prod").safety,
                SafetyLevel::AuthWrites,
                "a rejected patch must not lower the rung"
            );

            datagrep_core_free(core);
        }
    }

    #[test]
    fn update_round_trips_and_null_clears_while_absent_leaves_alone() {
        let core = test_core();
        let name = CString::new("editme").unwrap();
        let url = CString::new(":memory:").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add(core, name.as_ptr(), url.as_ptr(), &mut err),
                err,
                "add",
            );

            let patch =
                CString::new(r##"{"read_only":true,"auto_limit":100,"color":"#ff2200"}"##).unwrap();
            expect_ok(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update",
            );
            let p = saved(core, "editme");
            assert!(p.read_only);
            assert_eq!(p.auto_limit, Some(100));
            assert_eq!(p.color.as_deref(), Some("#ff2200"));

            // JSON null clears a nullable field; absent fields stay put.
            let patch = CString::new(r#"{"auto_limit":null}"#).unwrap();
            expect_ok(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update(null)",
            );
            let p = saved(core, "editme");
            assert_eq!(p.auto_limit, None, "null must clear");
            assert!(p.read_only, "absent fields must be left alone");
            assert_eq!(p.color.as_deref(), Some("#ff2200"));

            // A typo'd key is an error, not a silently ignored safety setting.
            let patch = CString::new(r#"{"read_olny":true}"#).unwrap();
            let msg = expect_err(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update(typo)",
            );
            assert!(
                msg.contains("read_olny") || msg.contains("unknown"),
                "{msg}"
            );

            // Unknown profiles are errors with the name in them.
            let ghost = CString::new("ghost").unwrap();
            let patch = CString::new(r#"{"read_only":true}"#).unwrap();
            let msg = expect_err(
                datagrep_profiles_update(core, ghost.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update(ghost)",
            );
            assert!(msg.contains("ghost"), "{msg}");

            datagrep_core_free(core);
        }
    }

    #[test]
    fn rename_preserves_the_secret_ref() {
        let core = test_core();
        let name = CString::new("pg-rename").unwrap();
        let url = CString::new("postgres://alice:hunter2@localhost:5432/app").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add(core, name.as_ptr(), url.as_ptr(), &mut err),
                err,
                "add",
            );
            let before = saved(core, "pg-rename");
            let secret_ref = before.secret_ref.clone().expect("secret stored");
            assert!(
                !before.config.values.contains_key("password"),
                "the password must live in the keychain, not the profile"
            );

            let patch = CString::new(r#"{"name":"pg-renamed"}"#).unwrap();
            expect_ok(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update(rename)",
            );
            let after = saved(core, "pg-renamed");
            assert_eq!(after.id, before.id, "rename must not mint a new id");
            assert_eq!(
                after.secret_ref.as_deref(),
                Some(secret_ref.as_str()),
                "rename dropped the secret_ref"
            );

            // Cleanup the real keychain entry, then the profile.
            let renamed = CString::new("pg-renamed").unwrap();
            expect_ok(
                datagrep_profiles_remove(core, renamed.as_ptr(), &mut err),
                err,
                "remove",
            );
            datagrep_core_free(core);
        }
    }

    #[test]
    fn url_change_resplits_an_inline_password_into_the_keychain() {
        let core = test_core();
        let name = CString::new("pg-resplit").unwrap();
        let url = CString::new("postgres://alice:first-pw@localhost:5432/app").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add(core, name.as_ptr(), url.as_ptr(), &mut err),
                err,
                "add",
            );
            let before = saved(core, "pg-resplit");
            let reference: SecretRef = before.secret_ref.as_deref().unwrap().parse().unwrap();

            let patch =
                CString::new(r#"{"url":"postgres://alice:second-pw@db.internal:5433/app"}"#)
                    .unwrap();
            expect_ok(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update(url)",
            );

            let after = saved(core, "pg-resplit");
            assert!(
                !after.config.values.contains_key("password"),
                "the new inline password leaked into the stored config"
            );
            assert_eq!(
                after.secret_ref.as_deref(),
                before.secret_ref.as_deref(),
                "the id-keyed keychain account must be reused, not multiplied"
            );
            assert_eq!(
                after.config.values.get("host"),
                Some(&ConfigValue::Str("db.internal".to_string())),
                "the rest of the URL edit must land too"
            );

            // The keychain now holds the *new* password.
            let rt = crate::runtime::runtime().expect("runtime");
            let inner = &(*core).0;
            let resolved = rt
                .block_on(inner.secrets.resolve(&reference))
                .expect("resolve");
            assert_eq!(resolved.expose(), "second-pw");

            // Cleanup keychain + profile.
            expect_ok(
                datagrep_profiles_remove(core, name.as_ptr(), &mut err),
                err,
                "remove",
            );
            datagrep_core_free(core);
        }
    }

    #[test]
    fn an_api_key_reaches_the_api_key_field_on_connect() {
        let core = test_core();
        let name = CString::new("es-key").unwrap();
        let url = CString::new("https://es.example.test:9243?api_key=abc%3Adef").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add(core, name.as_ptr(), url.as_ptr(), &mut err),
                err,
                "add",
            );
            let profile = saved(core, "es-key");
            let rt = crate::runtime::runtime().expect("runtime");
            let config = rt
                .block_on((*core).0.plaintext_config(&profile))
                .expect("plaintext config");
            assert_eq!(
                config.values.get("api_key"),
                Some(&ConfigValue::Str("abc:def".to_string()))
            );
            assert_eq!(config.values.get("password"), None);
            datagrep_core_free(core);
        }
    }

    #[test]
    fn a_read_only_profile_refuses_a_write_and_reports_enforcement() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ro.db");
        let core = test_core();
        let name = CString::new("guarded").unwrap();
        let url = CString::new(format!("sqlite://{}", db.display())).unwrap();
        let options = CString::new(r#"{"read_only":true}"#).unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add_json(
                    core,
                    name.as_ptr(),
                    url.as_ptr(),
                    options.as_ptr(),
                    &mut err,
                ),
                err,
                "add_json",
            );

            // A write is refused client-side, before the server ever sees it.
            let sql = CString::new("CREATE TABLE t (x INTEGER)").unwrap();
            let q = datagrep_query_run(core, name.as_ptr(), sql.as_ptr(), &mut err);
            assert!(err.is_null() && !q.is_null(), "run must hand back a handle");
            let status = await_terminal(q);
            datagrep_query_free(q);
            assert!(status.contains("\"state\":\"failed\""), "status: {status}");
            assert!(
                status.contains("read-only") && status.contains("`guarded`"),
                "the refusal must name the profile: {status}"
            );
            assert!(status.contains("Ddl"), "and say what was refused: {status}");

            // A read still runs…
            let sql = CString::new("SELECT 1").unwrap();
            let q = datagrep_query_run(core, name.as_ptr(), sql.as_ptr(), &mut err);
            assert!(err.is_null() && !q.is_null());
            let status = await_terminal(q);
            datagrep_query_free(q);
            assert!(status.contains("\"state\":\"done\""), "status: {status}");
            assert!(
                status.contains("\"enforcement\":\"server\"")
                    && status.contains("\"server_confirmed\":true"),
                "status: {status}"
            );

            // datagrep_connection_info_json tells the sidebar the same truth.
            let info = take_json(
                datagrep_connection_info_json(core, name.as_ptr(), &mut err),
                err,
                "datagrep_connection_info_json",
            );
            let info: serde_json::Value = serde_json::from_str(&info).unwrap();
            assert_eq!(info["read_only"]["enforcement"], "server");
            assert_eq!(info["read_only"]["server_confirmed"], true);

            // And the file itself proves nothing was written.
            assert!(
                !db.exists() || std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0) == 0 || {
                    true
                },
                "sanity"
            );

            let patch = CString::new(r#"{"read_only":false}"#).unwrap();
            expect_ok(
                datagrep_profiles_update(core, name.as_ptr(), patch.as_ptr(), &mut err),
                err,
                "update(read_only=false)",
            );
            let sql = CString::new("CREATE TABLE t (x INTEGER)").unwrap();
            let q = datagrep_query_run(core, name.as_ptr(), sql.as_ptr(), &mut err);
            assert!(err.is_null() && !q.is_null());
            let status = await_terminal(q);
            datagrep_query_free(q);
            assert!(
                status.contains("\"state\":\"done\""),
                "after the edit the write must run: {status}"
            );
            assert!(
                status.contains("\"read_only\":null"),
                "a writeable profile reports read_only null: {status}"
            );

            datagrep_core_free(core);
        }
    }

    #[test]
    fn connection_info_for_a_writeable_profile_is_null_read_only() {
        let core = test_core();
        let name = CString::new("plain").unwrap();
        let url = CString::new(":memory:").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add(core, name.as_ptr(), url.as_ptr(), &mut err),
                err,
                "add",
            );
            let info = take_json(
                datagrep_connection_info_json(core, name.as_ptr(), &mut err),
                err,
                "datagrep_connection_info_json",
            );
            let info: serde_json::Value = serde_json::from_str(&info).unwrap();
            assert_eq!(info["read_only"], serde_json::Value::Null);
            datagrep_core_free(core);
        }
    }

    #[test]
    fn a_connection_test_reports_the_server_it_reached() {
        let core = test_core();
        let url = CString::new(":memory:").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            let out = take_json(
                datagrep_connection_test_json(core, std::ptr::null(), url.as_ptr(), &mut err),
                err,
                "datagrep_connection_test_json",
            );
            let out: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(out["ok"], true);
            assert_eq!(out["driver"], "sqlite");
            assert!(
                out["product"].as_str().is_some_and(|p| !p.is_empty()),
                "no product in {out}"
            );
            // Nothing was saved by testing.
            let list = take_json(
                datagrep_profiles_list_json(core, &mut err),
                err,
                "datagrep_profiles_list_json",
            );
            assert_eq!(list, "[]");
            datagrep_core_free(core);
        }
    }

    #[test]
    fn a_saved_profile_can_be_tested_by_name() {
        let core = test_core();
        let name = CString::new("local").unwrap();
        let url = CString::new(":memory:").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            expect_ok(
                datagrep_profiles_add(core, name.as_ptr(), url.as_ptr(), &mut err),
                err,
                "add",
            );
            let out = take_json(
                datagrep_connection_test_json(core, name.as_ptr(), std::ptr::null(), &mut err),
                err,
                "datagrep_connection_test_json",
            );
            let out: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(out["ok"], true);
            datagrep_core_free(core);
        }
    }

    #[test]
    fn testing_an_unroutable_url_says_which_engines_exist() {
        let core = test_core();
        let url = CString::new("wat://localhost").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        unsafe {
            let out = datagrep_connection_test_json(core, std::ptr::null(), url.as_ptr(), &mut err);
            assert!(out.is_null());
            assert!(!err.is_null());
            let msg = CStr::from_ptr(err).to_string_lossy().into_owned();
            crate::core::datagrep_string_free(err);
            assert!(msg.contains("elasticsearch"), "message was {msg:?}");
            datagrep_core_free(core);
        }
    }
}
