pub mod engine;
pub mod ffi;
pub mod jni_bridge;
pub mod transport;

#[cfg(test)]
mod tests {
    use crate::ffi::*;
    use std::ffi::{CStr, CString};

    #[test]
    fn c_ffi_lifecycle_and_telemetry_work() {
        let dir = std::env::temp_dir().join(format!("rb-mobile-test-{}", uuid::Uuid::new_v4()));
        let data = CString::new(dir.to_string_lossy().as_ref()).unwrap();
        let dev = CString::new("TestPhone").unwrap();
        let os = CString::new("ios").unwrap();

        let eng = rb_engine_new(data.as_ptr(), data.as_ptr(), dev.as_ptr(), os.as_ptr());
        assert!(!eng.is_null());

        rb_update_telemetry(eng, 18.5, 2048, 6144, 64, 128, 92, 1);
        let st_ptr = rb_status_json(eng);
        assert!(!st_ptr.is_null());
        let st_str = unsafe { CStr::from_ptr(st_ptr).to_str().unwrap().to_string() };
        rb_free_string(st_ptr);
        assert!(st_str.contains("\"ok\":true"));
        assert!(st_str.contains("\"client_connected\":false"));

        rb_engine_free(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
