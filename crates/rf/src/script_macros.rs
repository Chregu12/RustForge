//! Synchronous macro entry points for the scripting prelude.

/// Create a row and return it. Panics if creation fails.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_create {
    ($model:ident) => {
        $crate::__rf_script_create!($model,)
    };
    ($model:ident, $($field:ident = $value:expr),* $(,)?) => {
        $model::create($crate::script::serde_json::json!({
            $((::core::stringify!($field)): $value),*
        }))
    };
}

/// Update a row and return the number of affected rows. Panics on errors.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_update {
    ($model:ident, $id:expr, $($field:ident = $value:expr),* $(,)?) => {
        $model::update_by_id($id, $crate::script::serde_json::json!({
            $((::core::stringify!($field)): $value),*
        }))
    };
}

/// Find a row by ID. Returns `None` if the row is absent and panics on errors.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_find {
    ($model:ident, $id:expr $(,)?) => {
        $model::find($id)
    };
}

/// Delete a row and return the number of affected rows. Panics on errors.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_delete {
    ($model:ident, $id:expr $(,)?) => {
        $model::destroy($id)
    };
}

/// Validate the current request and return the validated fields. Panics on errors.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_validate {
    ($($rules:tt)*) => {{
        #[allow(unused_imports)]
        use $crate::script::{rf_request, rf_validation};
        $crate::script::__run_script(async { $crate::validate!($($rules)*) })
            .expect("validate! failed")
    }};
}

/// Dispatch an event immediately or schedule a typed event for later.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_dispatch {
    ($first:ident . $second:ident $(, $($fields:tt)*)?) => {
        $crate::__rf_script_dispatch!(@named $first . $second $(, $($fields)*)?)
    };
    ($name:literal $(, $($fields:tt)*)?) => {
        $crate::__rf_script_dispatch!(@named $name $(, $($fields)*)?)
    };
    (@named $($event:tt)*) => {{
        #[allow(unused_imports)]
        use $crate::script::{rf_event_facade, serde_json};
        $crate::dispatch!($($event)*).expect("dispatch! failed")
    }};
    ($($event:tt)*) => {{
        use $crate::script::rf_event_facade;
        $crate::dispatch!($($event)*)
    }};
}

/// Access the current authentication context.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_auth {
    () => {
        $crate::script::Auth::user::<$crate::script::serde_json::Value>()
    };
    (id) => {
        $crate::script::Auth::id()
    };
    (check) => {
        $crate::script::Auth::check()
    };
    (guest) => {
        $crate::script::Auth::guest()
    };
    (login: $user:expr) => {
        $crate::script::Auth::login($user)
    };
    (logout) => {
        $crate::script::Auth::logout()
    };
    (attempt: $credentials:expr) => {
        $crate::script::Auth::attempt($credentials)
    };
}

/// Read and write the configured cache.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_cache {
    (put: $key:literal, $value:expr, $ttl:expr) => {
        $crate::script::Cache::put($key, $value, $ttl)
    };
    (forever: $key:literal, $value:expr) => {
        $crate::script::Cache::forever($key, $value)
    };
    (forget: $key:literal) => {
        $crate::script::Cache::forget($key)
    };
    (has: $key:literal) => {
        $crate::script::Cache::has($key)
    };
    (flush) => {
        $crate::script::Cache::flush()
    };
    (remember: $key:literal, $ttl:expr, $compute:expr) => {
        $crate::script::Cache::remember($key, $ttl, $compute)
    };
    (remember_forever: $key:literal, $compute:expr) => {
        $crate::script::Cache::remember_forever($key, $compute)
    };
    ($key:literal, $default:expr) => {
        $crate::script::Cache::get($key).unwrap_or_else(|| $default)
    };
    ($key:literal) => {
        $crate::script::Cache::get($key)
    };
}

/// Read and write files on the configured storage disk.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_storage {
    (put: $path:literal, $contents:expr) => {
        $crate::script::Storage::put($path, $contents)
    };
    (delete: $path:literal) => {
        $crate::script::Storage::delete($path)
    };
    (url: $path:literal) => {
        $crate::script::Storage::url($path)
    };
    (exists: $path:literal) => {
        $crate::script::Storage::exists($path)
    };
    (disk: $name:literal) => {
        $crate::script::Storage::disk($name)
    };
    ($path:literal) => {
        $crate::script::Storage::get($path)
    };
}

/// Send a plain-text email through the configured mail transport.
#[macro_export]
#[doc(hidden)]
macro_rules! __rf_script_send_mail {
    (to = $to:expr, subject = $subject:expr, body = $body:expr $(,)?) => {
        $crate::script::Mail::raw($to, $subject, $body)
    };
}

pub use crate::{
    __rf_script_auth as auth, __rf_script_cache as cache, __rf_script_create as create,
    __rf_script_delete as delete, __rf_script_dispatch as dispatch, __rf_script_find as find,
    __rf_script_send_mail as send_mail, __rf_script_storage as storage,
    __rf_script_update as update, __rf_script_validate as validate,
};
