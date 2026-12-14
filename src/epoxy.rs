//! OpenGL function lookup through libepoxy, the GL dispatch library GTK uses.
//!
//! libepoxy exports every GL entry point as a function pointer variable named
//! `epoxy_<name>`. Its initial value is a stub that resolves the real function
//! for the current context on first use, so reading the variable once is
//! enough. This replaces the `epoxy` crate, which only generated this lookup
//! and no longer builds without a lockfile (its `gl_generator` dependency
//! needs a yanked `xml-rs`).

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

#[cfg(unix)]
use libloading::os::unix::Library;
#[cfg(windows)]
use libloading::os::windows::Library;

static LIBRARY: OnceLock<Library> = OnceLock::new();

/// Opens libepoxy. Must be called before [`get_proc_addr`].
pub fn load() -> Result<(), libloading::Error> {
    if LIBRARY.get().is_some() {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    let library = unsafe { Library::new("libepoxy.0.dylib") }?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let library = unsafe { Library::new("libepoxy.so.0") }?;
    #[cfg(windows)]
    let library = Library::open_already_loaded("libepoxy-0.dll")
        .or_else(|_| Library::open_already_loaded("epoxy-0.dll"))?;

    // a concurrent call may have stored it first, which is just as good
    let _ = LIBRARY.set(library);
    Ok(())
}

/// Returns the address of the GL function `name` (e.g. `glClear`), or null if
/// libepoxy is not loaded or does not know the function.
pub fn get_proc_addr(name: &str) -> *const c_void {
    let Some(library) = LIBRARY.get() else {
        return ptr::null();
    };

    let symbol = format!("epoxy_{name}\0");
    // The symbol is the address of the pointer variable, read its value.
    unsafe { library.get::<*const *const c_void>(symbol.as_bytes()) }
        .map(|variable| unsafe { **variable })
        .unwrap_or(ptr::null())
}
