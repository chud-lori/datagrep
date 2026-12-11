use std::cell::OnceCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt;
use std::sync::Arc;

use datagrep_ffi::{
    datagrep_browse_statement, datagrep_catalog_children_json, datagrep_catalog_describe_json,
    datagrep_complete_forget, datagrep_complete_json, datagrep_core_free, datagrep_core_new,
    datagrep_derive_statement, datagrep_engine_install_json, datagrep_engines_json,
    datagrep_export_cancel, datagrep_export_formats_json, datagrep_export_free,
    datagrep_export_start, datagrep_export_status_json, datagrep_filter_operators_json,
    datagrep_mutate, datagrep_profiles_add, datagrep_profiles_list_json, datagrep_profiles_remove,
    datagrep_query_cancel, datagrep_query_free, datagrep_query_on_progress, datagrep_query_rows,
    datagrep_query_run, datagrep_query_status_json, datagrep_reread_documents, datagrep_rows_cell,
    datagrep_rows_cell_detail_json, datagrep_rows_cell_kind, datagrep_rows_column_names_json,
    datagrep_rows_columns, datagrep_rows_count, datagrep_rows_envelope_json, datagrep_rows_free,
    datagrep_rows_pending, datagrep_safety_evaluate_json, datagrep_safety_pending_json,
    datagrep_safety_satisfy, datagrep_sql_format, datagrep_ssh_host_key_json,
    datagrep_ssh_trust_host_key, datagrep_string_free, DatagrepCore, DatagrepExport, DatagrepQuery,
    DatagrepRows,
};
// Not re-exported at the crate root, unlike the rest of the ABI surface.
use datagrep_ffi::profiles::{
    datagrep_connection_info_json, datagrep_connection_test_with_json, datagrep_profiles_add_json,
    datagrep_profiles_get_json, datagrep_profiles_update,
};

use crate::model::WindowMeta;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn owned_string_from_ffi(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let owned = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { datagrep_string_free(p) };
    Some(owned)
}

fn error_from_ffi(err: *mut c_char) -> Error {
    Error(
        owned_string_from_ffi(err)
            .unwrap_or_else(|| "the engine failed without a message".to_owned()),
    )
}

fn nul_terminated(s: &str) -> Result<CString, Error> {
    CString::new(s).map_err(|_| Error(format!("`{}` contains a NUL byte", s.escape_debug())))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    Value,
    Null,
    Absent,
    Nested,
    Pending,
}

impl CellKind {
    fn from_raw(raw: u8) -> Self {
        match raw {
            1 => CellKind::Null,
            2 => CellKind::Absent,
            3 => CellKind::Nested,
            _ => CellKind::Value,
        }
    }
}

struct Handle(*mut DatagrepCore);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { datagrep_core_free(self.0) };
    }
}

// SAFETY: entry points share one Mutex-guarded Arc<CoreInner>; Qt already calls this off-thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

/// Cloning shares one engine handle, so a worker thread holding a clone keeps it alive.
#[derive(Clone)]
pub struct Core {
    raw: Arc<Handle>,
}

// The ABI serialises internally; macOS and Qt already call it from arbitrary threads.
unsafe impl Send for Core {}
unsafe impl Sync for Core {}

impl Core {
    pub fn open(profiles_db_path: &str) -> Result<Self, Error> {
        let path = nul_terminated(profiles_db_path)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_core_new(path.as_ptr(), &mut err) };
        if raw.is_null() {
            return Err(error_from_ffi(err));
        }
        Ok(Self {
            raw: Arc::new(Handle(raw)),
        })
    }

    pub fn profiles_add(&self, name: &str, url: &str) -> Result<(), Error> {
        let (name, url) = (nul_terminated(name)?, nul_terminated(url)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let added =
            unsafe { datagrep_profiles_add(self.raw.0, name.as_ptr(), url.as_ptr(), &mut err) };
        if added {
            Ok(())
        } else {
            Err(error_from_ffi(err))
        }
    }

    /// Nothing else forgets a connection: the secret and the saved row go together.
    pub fn remove_profile(&self, name: &str) -> Result<(), Error> {
        let name = nul_terminated(name)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let removed = unsafe { datagrep_profiles_remove(self.raw.0, name.as_ptr(), &mut err) };
        if removed {
            Ok(())
        } else {
            Err(error_from_ffi(err))
        }
    }

    pub fn profiles_list_json(&self) -> Result<String, Error> {
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_profiles_list_json(self.raw.0, &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// One level of children under `path_json`; never recurses, never crawls.
    pub fn catalog_children_json(&self, profile: &str, path_json: &str) -> Result<String, Error> {
        let (profile, path) = (nul_terminated(profile)?, nul_terminated(path_json)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            datagrep_catalog_children_json(self.raw.0, profile.as_ptr(), path.as_ptr(), &mut err)
        };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// Columns, indexes and stats for one object — fetched only when this is called.
    pub fn catalog_describe_json(&self, profile: &str, path_json: &str) -> Result<String, Error> {
        let (profile, path) = (nul_terminated(profile)?, nul_terminated(path_json)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            datagrep_catalog_describe_json(self.raw.0, profile.as_ptr(), path.as_ptr(), &mut err)
        };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// Candidates at a UTF-8 byte offset; the first call per connection lists its tables.
    pub fn complete_json(&self, profile: &str, text: &str, caret: usize) -> Result<String, Error> {
        let (profile, text) = (nul_terminated(profile)?, nul_terminated(text)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            datagrep_complete_json(self.raw.0, profile.as_ptr(), text.as_ptr(), caret, &mut err)
        };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    pub fn complete_forget(&self, profile: &str) {
        if let Ok(profile) = nul_terminated(profile) {
            unsafe { datagrep_complete_forget(self.raw.0, profile.as_ptr()) };
        }
    }

    pub fn profile_json(&self, name: &str) -> Result<String, Error> {
        let name = nul_terminated(name)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_profiles_get_json(self.raw.0, name.as_ptr(), &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    pub fn add_profile_json(&self, name: &str, url: &str, options_json: &str) -> Result<(), Error> {
        let (name, url) = (nul_terminated(name)?, nul_terminated(url)?);
        let options = nul_terminated(options_json)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let added = unsafe {
            datagrep_profiles_add_json(
                self.raw.0,
                name.as_ptr(),
                url.as_ptr(),
                options.as_ptr(),
                &mut err,
            )
        };
        if added {
            Ok(())
        } else {
            Err(error_from_ffi(err))
        }
    }

    pub fn update_profile(&self, name: &str, patch_json: &str) -> Result<(), Error> {
        let (name, patch) = (nul_terminated(name)?, nul_terminated(patch_json)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let updated = unsafe {
            datagrep_profiles_update(self.raw.0, name.as_ptr(), patch.as_ptr(), &mut err)
        };
        if updated {
            Ok(())
        } else {
            Err(error_from_ffi(err))
        }
    }

    pub fn connection_info_json(&self, name: &str) -> Result<String, Error> {
        let name = nul_terminated(name)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_connection_info_json(self.raw.0, name.as_ptr(), &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// Opens one connection and closes it again; nothing is saved by testing.
    pub fn test_connection_json(
        &self,
        name: &str,
        url: &str,
        options_json: &str,
    ) -> Result<String, Error> {
        let (name, url) = (nul_terminated(name)?, nul_terminated(url)?);
        let options = nul_terminated(options_json)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            datagrep_connection_test_with_json(
                self.raw.0,
                name.as_ptr(),
                url.as_ptr(),
                options.as_ptr(),
                &mut err,
            )
        };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// Key exchange only: what the SSH host offers, before anything is trusted or sent.
    pub fn ssh_host_key_json(&self, host: &str, port: u16) -> Result<String, Error> {
        let host = nul_terminated(host)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_ssh_host_key_json(self.raw.0, host.as_ptr(), port, &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    pub fn ssh_trust_host_key(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
    ) -> Result<(), Error> {
        let (host, fingerprint) = (nul_terminated(host)?, nul_terminated(fingerprint)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let trusted = unsafe {
            datagrep_ssh_trust_host_key(
                self.raw.0,
                host.as_ptr(),
                port,
                fingerprint.as_ptr(),
                &mut err,
            )
        };
        if trusted {
            Ok(())
        } else {
            Err(error_from_ffi(err))
        }
    }

    pub fn query(&self, profile: &str, sql: &str) -> Result<Query, Error> {
        let (profile, sql) = (nul_terminated(profile)?, nul_terminated(sql)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw =
            unsafe { datagrep_query_run(self.raw.0, profile.as_ptr(), sql.as_ptr(), &mut err) };
        if raw.is_null() {
            return Err(error_from_ffi(err));
        }
        Ok(Query {
            raw,
            progress: None,
        })
    }

    /// Returns at once; every row streams into `path` on the engine's own runtime.
    pub fn export(
        &self,
        profile: &str,
        sql: &str,
        format: &str,
        table: Option<&str>,
        path: &str,
    ) -> Result<Export, Error> {
        let (profile, sql) = (nul_terminated(profile)?, nul_terminated(sql)?);
        let (format, path) = (nul_terminated(format)?, nul_terminated(path)?);
        let table = table.map(nul_terminated).transpose()?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            datagrep_export_start(
                self.raw.0,
                profile.as_ptr(),
                sql.as_ptr(),
                format.as_ptr(),
                table.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
                path.as_ptr(),
                &mut err,
            )
        };
        if raw.is_null() {
            return Err(error_from_ffi(err));
        }
        Ok(Export { raw })
    }

    /// Blocks on the write; the caller runs it off the main loop.
    pub fn mutate_json(&self, profile: &str, batch_json: &str) -> Result<String, Error> {
        let (profile, batch) = (nul_terminated(profile)?, nul_terminated(batch_json)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw =
            unsafe { datagrep_mutate(self.raw.0, profile.as_ptr(), batch.as_ptr(), &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// What running `sql` would require of the user, without running it; mints the challenge.
    pub fn safety_evaluate_json(&self, profile: &str, sql: &str) -> Result<String, Error> {
        let (profile, sql) = (nul_terminated(profile)?, nul_terminated(sql)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            datagrep_safety_evaluate_json(self.raw.0, profile.as_ptr(), sql.as_ptr(), &mut err)
        };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// The challenges this connection has open — how a synchronous refusal is looked up.
    pub fn safety_pending_json(&self, profile: &str) -> Result<String, Error> {
        let profile = nul_terminated(profile)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_safety_pending_json(self.raw.0, profile.as_ptr(), &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    /// Reports what the user did; the engine judges it and either grants one run or refuses.
    pub fn safety_satisfy(
        &self,
        profile: &str,
        challenge: &str,
        attestation_json: &str,
    ) -> Result<(), Error> {
        let (profile, challenge) = (nul_terminated(profile)?, nul_terminated(challenge)?);
        let attestation = nul_terminated(attestation_json)?;
        let mut err: *mut c_char = std::ptr::null_mut();
        let cleared = unsafe {
            datagrep_safety_satisfy(
                self.raw.0,
                profile.as_ptr(),
                challenge.as_ptr(),
                attestation.as_ptr(),
                &mut err,
            )
        };
        if cleared {
            Ok(())
        } else {
            Err(error_from_ffi(err))
        }
    }

    /// What the server holds now for documents addressed by the very key their write used.
    pub fn reread_documents_json(
        &self,
        profile: &str,
        addresses_json: &str,
    ) -> Result<String, Error> {
        let (profile, addresses) = (nul_terminated(profile)?, nul_terminated(addresses_json)?);
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe {
            datagrep_reread_documents(self.raw.0, profile.as_ptr(), addresses.as_ptr(), &mut err)
        };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }
}

/// The statement one catalog object is read with, in its engine's own language.
pub fn browse_statement(
    driver_id: &str,
    path_json: &str,
    database: Option<&str>,
) -> Result<String, Error> {
    let (driver, path) = (nul_terminated(driver_id)?, nul_terminated(path_json)?);
    let database = database.map(nul_terminated).transpose()?;
    let mut err: *mut c_char = std::ptr::null_mut();
    let raw = unsafe {
        datagrep_browse_statement(
            driver.as_ptr(),
            path.as_ptr(),
            database.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            &mut err,
        )
    };
    owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
}

/// Clause-per-line SQL with upper-cased keywords; refused for an engine that is not SQL.
pub fn sql_format(driver_id: &str, sql: &str) -> Result<String, Error> {
    let (driver, sql) = (nul_terminated(driver_id)?, nul_terminated(sql)?);
    let mut err: *mut c_char = std::ptr::null_mut();
    let raw = unsafe { datagrep_sql_format(driver.as_ptr(), sql.as_ptr(), &mut err) };
    owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
}

/// Every engine this build can open, as the engine's JSON list.
pub fn engines_json() -> Result<String, Error> {
    owned_string_from_ffi(datagrep_engines_json())
        .ok_or_else(|| Error("the engine list is unavailable".to_owned()))
}

/// Downloads and verifies a sidecar engine. Blocking: call it off the main thread.
pub fn engine_install_json(engine_id: &str) -> Result<String, Error> {
    let id = nul_terminated(engine_id)?;
    let mut err: *mut c_char = std::ptr::null_mut();
    let raw = unsafe { datagrep_engine_install_json(id.as_ptr(), &mut err) };
    owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
}

/// The formats this engine can export, as the engine's JSON list.
pub fn export_formats_json(driver_id: &str) -> Result<String, Error> {
    let driver = nul_terminated(driver_id)?;
    owned_string_from_ffi(unsafe { datagrep_export_formats_json(driver.as_ptr()) })
        .ok_or_else(|| Error("the engine listed no export formats".to_owned()))
}

/// The filter operators this engine's results take, as the engine's JSON list.
pub fn filter_operators_json(driver_id: &str) -> Result<String, Error> {
    let driver = nul_terminated(driver_id)?;
    owned_string_from_ffi(unsafe { datagrep_filter_operators_json(driver.as_ptr()) })
        .ok_or_else(|| Error("the engine listed no filter operators".to_owned()))
}

/// `statement` with the spec's WHERE and ORDER BY, quoted by the engine.
pub fn derive_statement(
    driver_id: &str,
    statement: &str,
    spec_json: &str,
) -> Result<String, Error> {
    let (driver, statement, spec) = (
        nul_terminated(driver_id)?,
        nul_terminated(statement)?,
        nul_terminated(spec_json)?,
    );
    let mut err: *mut c_char = std::ptr::null_mut();
    let raw = unsafe {
        datagrep_derive_statement(driver.as_ptr(), statement.as_ptr(), spec.as_ptr(), &mut err)
    };
    owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
}

pub struct Export {
    raw: *mut DatagrepExport,
}

impl Export {
    pub fn status_json(&self) -> Result<String, Error> {
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_export_status_json(self.raw, &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    pub fn cancel(&self) {
        unsafe { datagrep_export_cancel(self.raw) };
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        unsafe { datagrep_export_free(self.raw) };
    }
}

type ProgressFn = Box<dyn Fn() + Send + Sync>;

pub struct Query {
    raw: *mut DatagrepQuery,
    progress: Option<Box<ProgressFn>>,
}

impl Query {
    /// `handler` runs on a tokio worker thread; hopping to the main context is its own job.
    pub fn on_progress(&mut self, handler: impl Fn() + Send + Sync + 'static) {
        let next: Box<ProgressFn> = Box::new(Box::new(handler));
        let ctx = (&*next as *const ProgressFn as *mut ProgressFn).cast::<c_void>();
        // Register before dropping the old closure: the ABI swaps (cb, ctx) under
        // the lock it fires from.
        unsafe { datagrep_query_on_progress(self.raw, Some(trampoline), ctx) };
        self.progress = Some(next);
    }

    /// A parked result keeps loading in the background and drives nothing.
    pub fn detach_progress(&mut self) {
        unsafe { datagrep_query_on_progress(self.raw, None, std::ptr::null_mut()) };
        self.progress = None;
    }

    pub fn status_json(&self) -> Result<String, Error> {
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_query_status_json(self.raw, &mut err) };
        owned_string_from_ffi(raw).ok_or_else(|| error_from_ffi(err))
    }

    pub fn cancel(&self) -> Option<String> {
        let mut outcome: *mut c_char = std::ptr::null_mut();
        unsafe { datagrep_query_cancel(self.raw, &mut outcome) };
        owned_string_from_ffi(outcome)
    }

    pub fn rows(&self, offset: u64, len: u64) -> Result<RowWindow, Error> {
        let mut err: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { datagrep_query_rows(self.raw, offset, len, &mut err) };
        if raw.is_null() {
            return Err(error_from_ffi(err));
        }
        Ok(RowWindow::adopt(raw, offset))
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // Detaches the callback, so no thread can still be reading `progress`.
        unsafe { datagrep_query_free(self.raw) };
        self.progress = None;
    }
}

extern "C" fn trampoline(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let handler = unsafe { &*ctx.cast::<ProgressFn>() };
    handler();
}

pub struct RowWindow {
    raw: *mut DatagrepRows,
    offset: u64,
    count: u64,
    columns: u32,
    pending: bool,
    // The fields the rows were read under; decoded at most once per window.
    names: OnceCell<Vec<String>>,
}

impl RowWindow {
    fn adopt(raw: *mut DatagrepRows, offset: u64) -> Self {
        unsafe {
            Self {
                offset,
                count: datagrep_rows_count(raw),
                columns: datagrep_rows_columns(raw),
                pending: datagrep_rows_pending(raw),
                names: OnceCell::new(),
                raw,
            }
        }
    }

    pub fn columns(&self) -> u32 {
        self.columns
    }

    pub fn pending(&self) -> bool {
        self.pending
    }

    // The ABI indexes row * cols + col, so an out-of-range column would read
    // another row's cell rather than fail.
    fn local(&self, row: u64, col: u32) -> Option<u64> {
        (self.contains(row) && col < self.columns).then(|| row - self.offset)
    }

    pub fn cell(&self, row: u64, col: u32) -> Option<&str> {
        let local = self.local(row, col)?;
        let mut len: usize = 0;
        let p = unsafe { datagrep_rows_cell(self.raw, local, col, &mut len) };
        if p.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), len) };
        std::str::from_utf8(bytes).ok()
    }

    pub fn kind(&self, row: u64, col: u32) -> Option<CellKind> {
        let local = self.local(row, col)?;
        Some(CellKind::from_raw(unsafe {
            datagrep_rows_cell_kind(self.raw, local, col)
        }))
    }

    pub fn cell_detail_json(&self, row: u64, col: u32) -> Option<String> {
        let local = self.local(row, col)?;
        owned_string_from_ffi(unsafe { datagrep_rows_cell_detail_json(self.raw, local, col) })
    }

    /// The field the grid's column `col` is projected from, which its title is not.
    pub fn column_name(&self, col: u32) -> Option<&str> {
        self.names
            .get_or_init(|| {
                owned_string_from_ffi(unsafe { datagrep_rows_column_names_json(self.raw) })
                    .and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
                    .unwrap_or_default()
            })
            .get(col as usize)
            .map(String::as_str)
    }

    pub fn envelope_json(&self, row: u64) -> Option<String> {
        if !self.contains(row) {
            return None;
        }
        owned_string_from_ffi(unsafe { datagrep_rows_envelope_json(self.raw, row - self.offset) })
    }
}

impl WindowMeta for RowWindow {
    fn offset(&self) -> u64 {
        self.offset
    }
    fn count(&self) -> u64 {
        self.count
    }
}

impl Drop for RowWindow {
    fn drop(&mut self) {
        unsafe { datagrep_rows_free(self.raw) };
    }
}
