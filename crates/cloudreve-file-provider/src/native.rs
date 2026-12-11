use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::ffi::{CStr, CString, c_char};

unsafe extern "C" {
    fn crfp_host_call(input: *const c_char) -> *mut c_char;
    fn crfp_host_free(value: *mut c_char);
}

pub fn call<T: DeserializeOwned>(request: Value) -> Result<T> {
    let input = CString::new(request.to_string())?;
    let output = unsafe { crfp_host_call(input.as_ptr()) };
    anyhow::ensure!(
        !output.is_null(),
        "Native File Provider bridge returned no response"
    );
    let response = unsafe { CStr::from_ptr(output) }.to_bytes().to_vec();
    unsafe { crfp_host_free(output) };
    let mut response: Value = serde_json::from_slice(&response)?;
    if let Some(error) = response.get("error").and_then(Value::as_str) {
        bail!("{error}");
    }
    serde_json::from_value(
        response
            .get_mut("value")
            .context("Missing native response")?
            .take(),
    )
    .map_err(Into::into)
}

pub async fn call_async<T: DeserializeOwned + Send + 'static>(request: Value) -> Result<T> {
    tokio::task::spawn_blocking(move || call(request)).await?
}
