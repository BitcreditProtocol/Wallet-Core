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

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bcr_push_preview(
    secret_keys: *const u8,
    secret_keys_len: usize,
    gift_wrap_json: *const u8,
    gift_wrap_json_len: usize,
    network: *const c_char,
) -> *mut c_char {
    let preview = catch_unwind(|| {
        let keys: Vec<PushKey> = unsafe { bytes(secret_keys, secret_keys_len) }
            .as_chunks::<KEY_LEN>()
            .0
            .iter()
            .filter_map(|k| PushKey::from_slice(k).ok())
            .collect();
        let gift_wrap_json =
            std::str::from_utf8(unsafe { bytes(gift_wrap_json, gift_wrap_json_len) })
                .unwrap_or_default();
        let network = (!network.is_null())
            .then(|| unsafe { CStr::from_ptr(network) }.to_str().ok())
            .flatten()
            .and_then(|n| Network::from_str(n).ok());
        match network {
            Some(network) => decrypt_push_preview(&keys, gift_wrap_json, network),
            None => Preview::GENERIC,
        }
    })
    .unwrap_or(Preview::GENERIC);
    CString::new(preview.to_json())
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bcr_push_preview_free(preview_json: *mut c_char) {
    if !preview_json.is_null() {
        drop(unsafe { CString::from_raw(preview_json) });
    }
}
