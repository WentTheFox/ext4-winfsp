//! Security descriptors for ext4 ownership and permission bits.
//!
//! WinFsp can translate between a POSIX `(uid, gid, mode)` triple and a
//! Windows security descriptor.  Handing Windows the descriptor makes it
//! enforce the mode bits per user, and a `SetSecurity` request (Explorer's
//! Security tab, `icacls`, `takeown`) comes back as a chmod/chown.
//!
//! A Windows account is not an ext4 uid, so a table says which Windows
//! account stands for which uid (`--uid-map`, and `--uid` for the account that
//! mounted the volume).  Ids that are not in the table get WinFsp's default
//! `S-1-5-88-1-<uid>` SIDs, which no real user holds: they can still be
//! granted through the "other" bits, but not through the owner or group ones.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};

use winfsp_sys::{
    FspDeleteSecurityDescriptor, FspPosixMapPermissionsToSecurityDescriptor,
    FspPosixMapSecurityDescriptorToPermissions, FspPosixSetUidMap, FspSetSecurityDescriptor,
};

const STATUS_SUCCESS: i32 = 0;

/// `OWNER_SECURITY_INFORMATION` and `GROUP_SECURITY_INFORMATION`.
pub const OWNER_INFORMATION: u32 = 0x1;
pub const GROUP_INFORMATION: u32 = 0x2;

/// An ext4 owner and permission set as a Windows would see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ownership {
    pub uid: u32,
    pub gid: u32,
    /// The inode's `i_mode`: file type and permission bits.
    pub mode: u32,
}

/// Builds and reads security descriptors, remembering the ones it built.
#[derive(Default)]
pub struct Acl {
    cache: Mutex<HashMap<Ownership, Arc<Vec<u8>>>>,
}

impl Acl {
    /// The self-relative security descriptor for `owner`.
    pub fn descriptor(&self, owner: Ownership) -> Result<Arc<Vec<u8>>> {
        let mut cache = self.cache.lock().unwrap();
        if let Some(found) = cache.get(&owner) {
            return Ok(found.clone());
        }
        let built = Arc::new(build(owner)?);
        if cache.len() > 4096 {
            cache.clear();
        }
        cache.insert(owner, built.clone());
        Ok(built)
    }

    /// The ownership `owner` has after `modification` (a `SetSecurity`
    /// request for the parts named by `information`) is applied to it.
    ///
    /// The owner and group are only taken from the request when it changes
    /// them; Windows hands over an arbitrary SID otherwise.
    pub fn apply(
        &self,
        owner: Ownership,
        information: u32,
        modification: *mut c_void,
    ) -> Result<Ownership> {
        let current = self.descriptor(owner)?;
        let mut merged: *mut c_void = std::ptr::null_mut();
        // SAFETY: `current` is a valid self-relative descriptor, and
        // `modification` is what WinFsp passed to `SetSecurity`.
        let status = unsafe {
            FspSetSecurityDescriptor(
                current.as_ptr() as *mut c_void,
                information,
                modification,
                &mut merged,
            )
        };
        if status != STATUS_SUCCESS {
            bail!("cannot merge the security descriptor (status {status:#x})");
        }
        let result = read(merged);
        // SAFETY: `merged` came from `FspSetSecurityDescriptor`.
        unsafe {
            FspDeleteSecurityDescriptor(merged, Some(set_security_descriptor_marker()));
        }
        let (uid, gid, mode) = result?;
        let new_uid = if information & OWNER_INFORMATION != 0 {
            uid
        } else {
            owner.uid
        };
        let new_gid = if information & GROUP_INFORMATION != 0 {
            gid
        } else {
            owner.gid
        };
        // Keep the file type bits; the descriptor only carries permissions.
        let mut permissions = mode & 0o7777;
        if new_uid == new_gid {
            // The owner and the group are one account, so their entries
            // merged and the group's own bits cannot be told from the owner's.
            // Treat the request as being about the owner.
            permissions = (permissions & !0o070) | (owner.mode & 0o070);
        }
        Ok(Ownership {
            uid: new_uid,
            gid: new_gid,
            mode: (owner.mode & !0o7777) | permissions,
        })
    }
}

/// `FspDeleteSecurityDescriptor` frees a descriptor according to the function
/// that created it, passed as an opaque pointer.
fn set_security_descriptor_marker() -> unsafe extern "C" fn() -> i32 {
    // SAFETY: only the address is used, as an identity.
    unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(*mut c_void, u32, *mut c_void, *mut *mut c_void) -> i32,
            unsafe extern "C" fn() -> i32,
        >(FspSetSecurityDescriptor)
    }
}

fn mapped_marker() -> unsafe extern "C" fn() -> i32 {
    // SAFETY: as above.
    unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(u32, u32, u32, *mut *mut c_void) -> i32,
            unsafe extern "C" fn() -> i32,
        >(FspPosixMapPermissionsToSecurityDescriptor)
    }
}

fn build(owner: Ownership) -> Result<Vec<u8>> {
    use windows_sys::Win32::Security::GetSecurityDescriptorLength;

    let mut sd: *mut c_void = std::ptr::null_mut();
    // SAFETY: plain call; `sd` receives a descriptor we free below.
    let status = unsafe {
        FspPosixMapPermissionsToSecurityDescriptor(owner.uid, owner.gid, owner.mode, &mut sd)
    };
    if status != STATUS_SUCCESS {
        bail!("cannot build a security descriptor (status {status:#x})");
    }
    // SAFETY: `sd` is a valid self-relative descriptor.
    let len = unsafe { GetSecurityDescriptorLength(sd) } as usize;
    // SAFETY: the descriptor is `len` bytes long.
    let bytes = unsafe { std::slice::from_raw_parts(sd as *const u8, len) }.to_vec();
    // SAFETY: `sd` came from the call above.
    unsafe { FspDeleteSecurityDescriptor(sd, Some(mapped_marker())) };
    Ok(bytes)
}

fn read(sd: *mut c_void) -> Result<(u32, u32, u32)> {
    let (mut uid, mut gid, mut mode) = (0u32, 0u32, 0u32);
    // SAFETY: `sd` is a valid descriptor; the outputs are plain integers.
    let status =
        unsafe { FspPosixMapSecurityDescriptorToPermissions(sd, &mut uid, &mut gid, &mut mode) };
    if status != STATUS_SUCCESS {
        bail!("cannot read the security descriptor (status {status:#x})");
    }
    Ok((uid, gid, mode))
}

/// A `--uid-map` entry: ext4 id and the Windows account standing for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdMapping {
    pub id: u32,
    /// A SID in string form (`S-1-5-21-...`) or an account name.
    pub account: String,
}

/// Parse `ID=ACCOUNT`.
pub fn parse_mapping(text: &str) -> Result<IdMapping, String> {
    let (id, account) = text
        .split_once('=')
        .ok_or_else(|| format!("expected ID=ACCOUNT, got {text:?}"))?;
    let id = id
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("{id:?} is not a numeric id"))?;
    let account = account.trim();
    if account.is_empty() {
        return Err("the account is empty".into());
    }
    Ok(IdMapping {
        id,
        account: account.to_string(),
    })
}

/// SID (string form) of the account running this process.
pub fn current_user_sid() -> Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    // SAFETY: standard token query; every handle and buffer is released.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            bail!("cannot open the process token");
        }
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            bail!("cannot read the process token");
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut text: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            bail!("cannot format the user SID");
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

/// Resolve an account name or SID string to a SID in binary form.
fn account_to_sid(account: &str) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::{GetLengthSid, LookupAccountNameW, SID_NAME_USE};

    let wide = widestring::U16CString::from_str(account).context("invalid account name")?;
    // SAFETY: standard SID lookups with buffers sized by the first call.
    unsafe {
        if account.starts_with("S-") {
            let mut sid = std::ptr::null_mut();
            if ConvertStringSidToSidW(wide.as_ptr(), &mut sid) == 0 {
                bail!("{account:?} is not a valid SID");
            }
            let len = GetLengthSid(sid) as usize;
            let bytes = std::slice::from_raw_parts(sid as *const u8, len).to_vec();
            LocalFree(sid);
            return Ok(bytes);
        }
        let (mut sid_len, mut dom_len) = (0u32, 0u32);
        let mut kind: SID_NAME_USE = 0;
        LookupAccountNameW(
            std::ptr::null(),
            wide.as_ptr(),
            std::ptr::null_mut(),
            &mut sid_len,
            std::ptr::null_mut(),
            &mut dom_len,
            &mut kind,
        );
        if sid_len == 0 {
            bail!("no Windows account is named {account:?}");
        }
        let mut sid = vec![0u8; sid_len as usize];
        let mut domain = vec![0u16; dom_len as usize];
        if LookupAccountNameW(
            std::ptr::null(),
            wide.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut dom_len,
            &mut kind,
        ) == 0
        {
            bail!("no Windows account is named {account:?}");
        }
        Ok(sid)
    }
}

/// Tell WinFsp which Windows account stands for which ext4 id.  Ids left out
/// keep WinFsp's default SIDs.
pub fn install_id_map(entries: &[IdMapping]) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut sids = Vec::with_capacity(entries.len());
    for entry in entries {
        sids.push(account_to_sid(&entry.account)?);
    }
    let mut ids: Vec<u32> = entries.iter().map(|e| e.id).collect();
    let mut pointers: Vec<*mut c_void> = sids.iter_mut().map(|s| s.as_mut_ptr().cast()).collect();
    // SAFETY: the arrays are parallel, `entries.len()` long, and WinFsp copies
    // what it needs before returning.
    let status =
        unsafe { FspPosixSetUidMap(ids.as_mut_ptr(), pointers.as_mut_ptr(), ids.len() as u32) };
    if status != STATUS_SUCCESS {
        bail!("WinFsp rejected the id map (status {status:#x})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The WinFsp DLL is delay-loaded; skip where it is not installed.
    fn winfsp_available() -> bool {
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
        let name = widestring::U16CString::from_str("winfsp-x64.dll").unwrap();
        !unsafe { LoadLibraryW(name.as_ptr()) }.is_null()
    }

    #[test]
    fn parses_mappings() {
        assert_eq!(
            parse_mapping("1000=S-1-5-21-1-2-3-1001").unwrap(),
            IdMapping {
                id: 1000,
                account: "S-1-5-21-1-2-3-1001".into()
            }
        );
        assert!(parse_mapping("1000").is_err());
        assert!(parse_mapping("x=me").is_err());
        assert!(parse_mapping("5=").is_err());
    }

    #[test]
    fn permissions_survive_a_round_trip() {
        if !winfsp_available() {
            return;
        }
        let acl = Acl::default();
        for mode in [0o100644, 0o100600, 0o100755, 0o040755, 0o040700, 0o100444] {
            let owner = Ownership {
                uid: 1000,
                gid: 100,
                mode,
            };
            let sd = acl.descriptor(owner).unwrap();
            assert!(!sd.is_empty());
            let (uid, gid, back) = read(sd.as_ptr() as *mut c_void).unwrap();
            assert_eq!((uid, gid), (1000, 100), "owner of {mode:o}");
            assert_eq!(back & 0o7777, mode & 0o7777, "permissions of {mode:o}");
        }
    }

    /// A private group (uid 1000, gid 1000) merges the owner and group entries;
    /// changing the owner's permissions must not touch the group's bits.
    #[test]
    fn a_shared_owner_and_group_keep_their_group_bits() {
        if !winfsp_available() {
            return;
        }
        let acl = Acl::default();
        let owner = Ownership {
            uid: 1000,
            gid: 1000,
            mode: 0o100640,
        };
        let sd = acl.descriptor(owner).unwrap();
        // Applying a descriptor that came from the same ownership changes nothing.
        let same = acl.apply(owner, 0x4, sd.as_ptr() as *mut c_void).unwrap();
        assert_eq!(same, owner);
        // The owner now reads and writes only: the group bits stay as they were.
        let narrower = acl
            .descriptor(Ownership {
                mode: 0o100600,
                ..owner
            })
            .unwrap();
        let changed = acl
            .apply(owner, 0x4, narrower.as_ptr() as *mut c_void)
            .unwrap();
        assert_eq!(changed.mode & 0o700, 0o600);
        assert_eq!(changed.mode & 0o070, 0o040);
    }

    #[test]
    fn different_modes_give_different_descriptors() {
        if !winfsp_available() {
            return;
        }
        let acl = Acl::default();
        let a = acl
            .descriptor(Ownership {
                uid: 1,
                gid: 1,
                mode: 0o100600,
            })
            .unwrap();
        let b = acl
            .descriptor(Ownership {
                uid: 1,
                gid: 1,
                mode: 0o100644,
            })
            .unwrap();
        assert_ne!(*a, *b);
    }
}
