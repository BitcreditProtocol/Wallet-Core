use std::{
    ffi::{CStr, CString, c_char},
    panic::catch_unwind,
    str::FromStr,
};

use bitcoin::Network;

use crate::preview::{Preview, PushKey, decrypt_push_preview};

const KEY_LEN: usize = 32;

unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

/// Returns the notification text as a JSON object `{"title","body","specific"}`; free it with `bcr_push_preview_free`.
///
/// # Safety
/// `keys` points to `keys_len` bytes holding concatenated 32-byte secret keys, `event` to `event_len` bytes,
/// and `network` to a NUL-terminated name (`bitcoin`, `testnet`, `testnet4`, `signet`, `regtest`).
/// Null pointers are treated as missing input. The caller wipes its own copy of the keys.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bcr_push_preview(
    keys: *const u8,
    keys_len: usize,
    event: *const u8,
    event_len: usize,
    network: *const c_char,
) -> *mut c_char {
    let preview = catch_unwind(|| {
        let keys: Vec<PushKey> = unsafe { bytes(keys, keys_len) }
            .as_chunks::<KEY_LEN>()
            .0
            .iter()
            .filter_map(|k| PushKey::from_slice(k).ok())
            .collect();
        let event = std::str::from_utf8(unsafe { bytes(event, event_len) }).unwrap_or_default();
        let network = (!network.is_null())
            .then(|| unsafe { CStr::from_ptr(network) }.to_str().ok())
            .flatten()
            .and_then(|n| Network::from_str(n).ok());
        match network {
            Some(network) => decrypt_push_preview(&keys, event, network),
            None => Preview::GENERIC,
        }
    })
    .unwrap_or(Preview::GENERIC);
    CString::new(preview.to_json())
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// `text` is null or a pointer returned by `bcr_push_preview` that has not been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bcr_push_preview_free(text: *mut c_char) {
    if !text.is_null() {
        drop(unsafe { CString::from_raw(text) });
    }
}
