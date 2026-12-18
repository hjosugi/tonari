//! All OpenSSL consumers use the process default library context. Check
//! policy before creating identities, starting GLib or initializing GTK.
use std::ffi::{c_char, c_int, c_void};
use std::ptr;

use anyhow::{Context, Result, ensure};
use foreign_types::ForeignTypeRef;
use openssl::{cipher::Cipher, cipher_ctx::CipherCtxRef, md::Md};

unsafe extern "C" {
    fn OSSL_PROVIDER_available(ctx: *mut openssl_sys::OSSL_LIB_CTX, name: *const c_char) -> c_int;
    fn EVP_CIPHER_CTX_get_original_iv(
        ctx: *mut openssl_sys::EVP_CIPHER_CTX,
        buf: *mut c_void,
        len: usize,
    ) -> c_int;
}

pub fn enabled() -> bool {
    openssl::init();
    // SAFETY: null selects the default library context. No policy mutation.
    unsafe { openssl_sys::EVP_default_properties_is_fips_enabled(ptr::null_mut()) == 1 }
}

pub fn check(requested: bool, report: bool) -> Result<()> {
    let default = enabled();
    // SAFETY: a static C string and the default context. This queries an
    // already active provider without loading a fallback.
    let active = unsafe { OSSL_PROVIDER_available(ptr::null_mut(), c"fips".as_ptr()) == 1 };
    let kernel =
        std::fs::read_to_string("/proc/sys/crypto/fips_enabled").is_ok_and(|s| s.trim() == "1");
    if report {
        println!("{}", openssl::version::version());
        println!(
            "kernel FIPS flag: {kernel}, OpenSSL fips provider active: {active}, default fips=yes: {default}"
        );
        println!(
            "This checks runtime configuration only. Verify the module certificate and deployment separately."
        );
    }
    if !requested && !default && !kernel {
        return Ok(());
    }
    ensure!(
        active && default,
        "FIPS required: configure OpenSSL 3 with an active FIPS provider and default_properties = fips=yes"
    );
    ensure!(
        openssl::version::number() >> 28 == 3,
        "FIPS mode requires OpenSSL 3.x"
    );
    let props = Some("provider=fips,fips=yes");
    Cipher::fetch(None, "AES-256-GCM", props).context("FIPS AES-256-GCM unavailable")?;
    for algorithm in ["SHA256", "SHA384"] {
        Md::fetch(None, algorithm, props).context("FIPS digest unavailable")?;
    }
    openssl::pkey::PKey::ec_gen("P-256").context("FIPS P-256 key generation unavailable")?;
    log::info!("OpenSSL FIPS policy active (TLS 1.3, P-256, AES-256-GCM)");
    Ok(())
}

/// Read the internally generated 96-bit GCM IV after encryption.
pub fn generated_iv(ctx: &CipherCtxRef) -> Result<[u8; 12]> {
    let mut iv = [0u8; 12];
    // SAFETY: the borrowed context is live and the destination has exactly
    // the number of writable bytes passed to this OpenSSL 3 function.
    let ok =
        unsafe { EVP_CIPHER_CTX_get_original_iv(ctx.as_ptr(), iv.as_mut_ptr().cast(), iv.len()) };
    ensure!(ok == 1, "cannot retrieve the GCM IV");
    Ok(iv)
}
