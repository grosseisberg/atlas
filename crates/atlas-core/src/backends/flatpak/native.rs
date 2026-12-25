//! Optional libflatpak ABI. Query the same transaction plan as Flatpak's
//! updater, including missing related extensions, without running it.
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

use libloading::Library;

use crate::{AtlasError, Result};

type Ptr = *mut c_void;
type Open = unsafe extern "C" fn(Ptr, Ptr) -> Ptr;
type OpenNamed = unsafe extern "C" fn(*const c_char, Ptr, Ptr) -> Ptr;
type List = unsafe extern "C" fn(Ptr, Ptr, Ptr) -> *mut Array;
type Format = unsafe extern "C" fn(Ptr) -> *const c_char;
type Unref = unsafe extern "C" fn(Ptr);
type FreeArray = unsafe extern "C" fn(*mut Array);

/// Public GPtrArray layout.
#[repr(C)]
struct Array {
    data: *const Ptr,
    len: u32,
}

pub(super) fn library() -> Option<&'static Library> {
    // Keep GObject types and their registered callbacks loaded for the
    // process lifetime. The library is optional on systems without Flatpak.
    static LIB: OnceLock<Option<Library>> = OnceLock::new();
    LIB.get_or_init(|| unsafe { Library::new("libflatpak.so.0").ok() })
        .as_ref()
}

pub(super) fn pending(lib: &Library, scopes: &str) -> Result<Vec<String>> {
    let missing = |e: libloading::Error| AtlasError::Metadata(e.to_string());
    let mut refs = Vec::new();
    let scopes: std::collections::BTreeSet<_> = scopes
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    // SAFETY: libflatpak.so.0 and its GLib dependencies export these C
    // signatures. NULL cancellable and GError** are allowed. Each constructor
    // and list returns an owned reference; copy borrowed strings before
    // dropping the owning array. No GLib pointers leave this worker.
    unsafe {
        let user = lib
            .get::<Open>(b"flatpak_installation_new_user")
            .map_err(missing)?;
        let system = lib
            .get::<Open>(b"flatpak_installation_new_system")
            .map_err(missing)?;
        let named = lib
            .get::<OpenNamed>(b"flatpak_installation_new_system_with_id")
            .map_err(missing)?;
        let list = lib
            .get::<List>(b"flatpak_installation_list_installed_refs_for_update")
            .map_err(missing)?;
        let format = lib
            .get::<Format>(b"flatpak_ref_format_ref_cached")
            .map_err(missing)?;
        let unref = lib.get::<Unref>(b"g_object_unref").map_err(missing)?;
        let free = lib
            .get::<FreeArray>(b"g_ptr_array_unref")
            .map_err(missing)?;
        for scope in scopes {
            let failure =
                || AtlasError::Metadata(format!("Could not check Flatpak installation {scope}"));
            let install = match scope {
                "user" => user(null_mut(), null_mut()),
                "system" => system(null_mut(), null_mut()),
                id => named(
                    CString::new(id).map_err(|_| failure())?.as_ptr(),
                    null_mut(),
                    null_mut(),
                ),
            };
            if install.is_null() {
                return Err(failure());
            }
            let array = list(install, null_mut(), null_mut());
            unref(install);
            if array.is_null() {
                return Err(failure());
            }
            for index in 0..(*array).len as usize {
                let text = format(*(*array).data.add(index));
                if !text.is_null() {
                    refs.push(CStr::from_ptr(text).to_string_lossy().into_owned());
                }
            }
            free(array);
        }
    }
    refs.sort();
    refs.dedup();
    Ok(refs)
}
