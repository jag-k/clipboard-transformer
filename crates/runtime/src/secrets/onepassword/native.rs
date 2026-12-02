//! Loads `op_sdk_ipc_client` from the installed 1Password app.

use std::path::PathBuf;
use std::sync::OnceLock;

use zeroize::Zeroizing;

use super::{Transport, TransportError};

/// `int32_t op_sdk_ipc_send_message(const uint8_t *msg, size_t msg_len,
/// uint8_t **out_buf, size_t *out_len, size_t *out_cap)`
type SendMessage =
    unsafe extern "C" fn(*const u8, usize, *mut *mut u8, *mut usize, *mut usize) -> i32;
/// `void op_sdk_ipc_free_response(uint8_t *buf, size_t len, size_t cap)`
type FreeResponse = unsafe extern "C" fn(*mut u8, usize, usize);

struct Library {
    // Kept loaded for the life of the process: the library owns IPC state
    // and is never unloaded, as in the official SDKs.
    _library: libloading::Library,
    send: SendMessage,
    free: FreeResponse,
}

/// The process-wide library, loaded once on first successful use.
static LIBRARY: OnceLock<Library> = OnceLock::new();

pub(super) struct NativeTransport {
    library: &'static Library,
}

impl NativeTransport {
    pub(super) fn load() -> Result<Self, TransportError> {
        if let Some(library) = LIBRARY.get() {
            return Ok(Self { library });
        }
        let path = library_candidates()
            .into_iter()
            .find(|path| path.is_file())
            .ok_or(TransportError::Unavailable(
                "the 1Password desktop app is not installed",
            ))?;
        let loaded = load_library(&path)?;
        Ok(Self {
            library: LIBRARY.get_or_init(|| loaded),
        })
    }
}

fn load_library(path: &std::path::Path) -> Result<Library, TransportError> {
    const UNLOADABLE: TransportError =
        TransportError::Unavailable("cannot load the 1Password desktop integration library");
    // SAFETY: the path is the absolute location of the library shipped inside
    // the installed 1Password app, the same file the official SDKs load.
    let library = unsafe { libloading::Library::new(path) }.map_err(|_| UNLOADABLE)?;
    // SAFETY: the symbol types match the C declarations above, which the
    // official SDKs use for these exports.
    let send = unsafe { library.get::<SendMessage>(b"op_sdk_ipc_send_message\0") }
        .map(|symbol| *symbol)
        .map_err(|_| UNLOADABLE)?;
    // SAFETY: as above.
    let free = unsafe { library.get::<FreeResponse>(b"op_sdk_ipc_free_response\0") }
        .map(|symbol| *symbol)
        .map_err(|_| UNLOADABLE)?;
    Ok(Library {
        _library: library,
        send,
        free,
    })
}

impl Transport for NativeTransport {
    fn send(&self, message: &[u8]) -> Result<Zeroizing<Vec<u8>>, TransportError> {
        let mut out = std::ptr::null_mut::<u8>();
        let mut len = 0usize;
        let mut cap = 0usize;
        // SAFETY: `message` is a valid buffer for its length, and the out
        // pointers are valid for writes for the duration of the call.
        let code = unsafe {
            (self.library.send)(
                message.as_ptr(),
                message.len(),
                &mut out,
                &mut len,
                &mut cap,
            )
        };
        if code != 0 {
            return Err(TransportError::from_return_code(code));
        }
        if out.is_null() {
            return Ok(Zeroizing::new(Vec::new()));
        }
        // SAFETY: on success the library returns an owned buffer of `len`
        // initialized bytes that stays valid until it is freed below.
        let response = unsafe {
            let bytes = Zeroizing::new(std::slice::from_raw_parts(out, len).to_vec());
            // The buffer may hold secrets; clear it before handing it back.
            std::ptr::write_bytes(out, 0, len);
            (self.library.free)(out, len, cap);
            bytes
        };
        Ok(response)
    }
}

pub(super) fn library_installed() -> bool {
    LIBRARY.get().is_some() || library_candidates().iter().any(|path| path.is_file())
}

/// The fixed install locations the official SDKs search, in their order.
fn library_candidates() -> Vec<PathBuf> {
    let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    let mut candidates = Vec::new();
    if cfg!(target_os = "macos") {
        let relative = "Applications/1Password.app/Contents/Frameworks/libop_sdk_ipc_client.dylib";
        candidates.push(PathBuf::from("/").join(relative));
        candidates.extend(home.map(|home| home.join(relative)));
    } else if cfg!(target_os = "linux") {
        candidates.extend(
            [
                "/usr/bin/1password/libop_sdk_ipc_client.so",
                "/opt/1Password/libop_sdk_ipc_client.so",
                "/snap/bin/1password/libop_sdk_ipc_client.so",
            ]
            .map(PathBuf::from),
        );
    } else if cfg!(windows) {
        let local = home.map(|home| home.join("AppData").join("Local").join("1Password"));
        if let Some(local) = &local {
            candidates.push(local.join("op_sdk_ipc_client.dll"));
        }
        for (variable, fallback) in [
            ("ProgramFiles", r"C:\Program Files"),
            ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
        ] {
            let base =
                std::env::var_os(variable).map_or_else(|| PathBuf::from(fallback), PathBuf::from);
            candidates.push(base.join(r"1Password\app\8\op_sdk_ipc_client.dll"));
        }
        if let Some(local) = local {
            candidates.push(local.join(r"app\8\op_sdk_ipc_client.dll"));
        }
    }
    candidates
}
