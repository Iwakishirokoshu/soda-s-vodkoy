// Adapted from VODKA streamline.rs (8ae22b0).
use std::ffi::c_void;
#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);
fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(Some(0)).collect()
}

pub(crate) fn verify_signed_by(path: &std::path::Path, signer: &str) -> Result<(), String> {
    verify(path, Some(signer))
}

fn verify(path: &std::path::Path, signer: Option<&str>) -> Result<(), String> {
    #[repr(C)]
    struct FileInfo {
        size: u32,
        path: *const u16,
        file: *mut c_void,
        subject: *const Guid,
    }
    #[repr(C)]
    struct TrustData {
        size: u32,
        policy_callback_data: *mut c_void,
        sip_client_data: *mut c_void,
        ui_choice: u32,
        revocation_checks: u32,
        union_choice: u32,
        file: *mut FileInfo,
        state_action: u32,
        state_data: *mut c_void,
        url_reference: *const u16,
        provider_flags: u32,
        ui_context: u32,
        signature_settings: *mut c_void,
    }
    /// The start of `CRYPT_PROVIDER_CERT` (`wintrust.h`): what is read of it.
    #[repr(C)]
    struct ProviderCert {
        size: u32,
        cert: *const c_void,
    }
    #[link(name = "wintrust")]
    unsafe extern "system" {
        fn WinVerifyTrust(window: *mut c_void, action: *const Guid, data: *mut TrustData) -> i32;
        fn WTHelperProvDataFromStateData(state: *mut c_void) -> *mut c_void;
        fn WTHelperGetProvSignerFromChain(
            provider: *mut c_void,
            signer: u32,
            counter_signer: i32,
            counter: u32,
        ) -> *mut c_void;
        fn WTHelperGetProvCertFromChain(signer: *mut c_void, cert: u32) -> *mut ProviderCert;
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CertGetNameStringW(
            cert: *const c_void,
            kind: u32,
            flags: u32,
            kind_parameter: *const c_void,
            name: *mut u16,
            length: u32,
        ) -> u32;
    }
    /// `CERT_NAME_SIMPLE_DISPLAY_TYPE`.
    const SIMPLE_DISPLAY: u32 = 4;
    const GENERIC_VERIFY_V2: Guid = Guid(0x00aac56b, 0xcd44, 0x11d0, [0x8c, 0xc2, 0x00, 0xc0, 0x4f, 0xc2, 0x95, 0xee]);
    let name = wide(path.as_os_str());
    let mut file = FileInfo { size: size_of::<FileInfo>() as u32, path: name.as_ptr(), file: std::ptr::null_mut(), subject: std::ptr::null() };
    let mut data = TrustData {
        size: size_of::<TrustData>() as u32,
        policy_callback_data: std::ptr::null_mut(),
        sip_client_data: std::ptr::null_mut(),
        ui_choice: 2,        // WTD_UI_NONE
        revocation_checks: 0, // WTD_REVOKE_NONE
        union_choice: 1,     // WTD_CHOICE_FILE
        file: &mut file,
        state_action: 1, // WTD_STATEACTION_VERIFY
        state_data: std::ptr::null_mut(),
        url_reference: std::ptr::null(),
        // NR verification must stay offline, including chain retrieval.
        // Preserve Streamline's existing policy for its own components.
        provider_flags: if signer.is_some() { 0x1010 } else { 0x10 }, // WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE
        ui_context: 0,
        signature_settings: std::ptr::null_mut(),
    };
    // SAFETY: structures of the layouts `wintrust.h` gives, alive for the
    // calls; the signer's certificate is read from the verification's
    // state while it is open (the first certificate of the first signer's
    // chain is the one it signed with), and the state is closed again.
    let (status, signed_by) = unsafe {
        let status = WinVerifyTrust(std::ptr::null_mut(), &GENERIC_VERIFY_V2, &mut data);
        let signed_by = if status == 0 && signer.is_some() {
            let provider = WTHelperProvDataFromStateData(data.state_data);
            let first = if provider.is_null() {
                std::ptr::null_mut()
            } else {
                WTHelperGetProvSignerFromChain(provider, 0, 0, 0)
            };
            let cert = if first.is_null() {
                std::ptr::null_mut()
            } else {
                WTHelperGetProvCertFromChain(first, 0)
            };
            if cert.is_null() || (*cert).cert.is_null() {
                None
            } else {
                let mut name = [0u16; 256];
                let length = CertGetNameStringW(
                    (*cert).cert,
                    SIMPLE_DISPLAY,
                    0,
                    std::ptr::null(),
                    name.as_mut_ptr(),
                    name.len() as u32,
                );
                // The count includes the terminating null; 1 is no name.
                (length > 1).then(|| String::from_utf16_lossy(&name[..length as usize - 1]))
            }
        } else {
            None
        };
        data.state_action = 2; // WTD_STATEACTION_CLOSE
        WinVerifyTrust(std::ptr::null_mut(), &GENERIC_VERIFY_V2, &mut data);
        (status, signed_by)
    };
    if status != 0 {
        return Err(format!("{} is not validly signed (WinVerifyTrust {:#010x})", path.display(), status as u32));
    }
    match (signer, signed_by) {
        (None, _) => Ok(()),
        (Some(wanted), Some(name)) if name == wanted => Ok(()),
        (Some(wanted), Some(name)) => {
            Err(format!("{} is signed by {name}, not {wanted}", path.display()))
        }
        (Some(wanted), None) => Err(format!(
            "{}: who signed it could not be read (wanted {wanted})",
            path.display()
        )),
    }
}
