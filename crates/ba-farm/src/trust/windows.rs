//! Secure trust storage on Windows.
//!
//! `trust.rs` keeps its platform code behind a small `secure` module with five entry points: a
//! private directory, a non-blocking exclusive lock, bounded reads and durable atomic writes. This
//! is the Windows implementation of that interface.
//!
//! Nothing here repairs or widens access, and nothing regenerates an identity: every check that
//! fails returns an error. The exact shape of the store:
//!
//! - The directory is created with an explicit, protected DACL that grants full control to the
//!   current user and to nobody else (no `SYSTEM`, `Administrators`, `Everyone` or `CREATOR OWNER`
//!   entry). Its owner must be that user or the default owner SID of the creating token. On
//!   elevated Windows sessions the default owner can be Administrators; it gets no ACL grant.
//! - Every object is opened with `FILE_FLAG_OPEN_REPARSE_POINT` and rejected when it is a reparse
//!   point, when its hard-link count is not one, or when its DACL names any other principal.
//! - Network storage is refused twice: the requested root must not be a remote drive, and the path
//!   the directory handle finally resolves to must not be a UNC path, a remote drive or a redirector
//!   device (`\Device\Mup` and friends), which also catches shares mounted into a local folder.
//! - `identity.key` is sealed with user-scope DPAPI (no `CRYPTPROTECT_LOCAL_MACHINE`), so a copied
//!   ciphertext is useless to another Windows account. Unsealing a file that cannot be unsealed is an
//!   error, never a reason to mint a fresh key.
//! - Writes go to a fresh private temporary file in the same directory, are flushed with
//!   `FlushFileBuffers` and moved into place with `MoveFileExW` and `MOVEFILE_WRITE_THROUGH`.

use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::slice;

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_LOCK_VIOLATION, ERROR_SUCCESS, GENERIC_READ,
    GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, ACL_SIZE_INFORMATION, AclSizeInformation,
    AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE, CopySid, DACL_SECURITY_INFORMATION, EqualSid,
    GetAce, GetAclInformation, GetLengthSid, GetTokenInformation, INHERIT_ONLY_ACE, INHERITED_ACE,
    InitializeAcl, InitializeSecurityDescriptor, MakeSelfRelativeSD, OBJECT_INHERIT_ACE,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_INFORMATION_CLASS, TOKEN_OWNER,
    TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetDriveTypeW, GetFileAttributesW, GetFileInformationByHandle,
    GetFinalPathNameByHandleW, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING,
    READ_CONTROL, VOLUME_NAME_DOS, VOLUME_NAME_NT,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `ACCESS_ALLOWED_ACE_TYPE`: the only ACE type a trust object may carry.
const ACE_TYPE_ACCESS_ALLOWED: u8 = 0;
/// `SECURITY_DESCRIPTOR_REVISION`: the only revision Windows defines.
const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
/// `DRIVE_REMOTE` from `GetDriveTypeW`.
const DRIVE_REMOTE: u32 = 4;
/// Everything the private DACL grants, to the owner and to nobody else.
const PRIVATE_ACCESS: u32 = FILE_ALL_ACCESS;
/// Wrapper magic in front of the DPAPI blob in `identity.key`.
const KEY_MAGIC: &[u8] = b"baku.farm.identity.dpapi.v1\n";
/// Application entropy mixed into DPAPI, so another program's blob cannot be substituted.
const KEY_ENTROPY: &[u8] = b"baku.farm.identity.dpapi.v1.entropy";
/// DPAPI headers, integrity data and padding stay far below this.
const DPAPI_OVERHEAD: usize = 4096;
/// Bound on a SID string in diagnostics.
const MAX_SID_TEXT: usize = 256;

/// Create the directory if needed and make it an owner-only, local folder of this user.
pub fn prepare_dir(dir: &Path) -> Result<()> {
    let user = Sid::current_user()?;
    let default_owner = Sid::token_owner()?;
    let absolute = std::path::absolute(dir)
        .with_context(|| format!("resolve the farm trust directory {}", dir.display()))?;
    ensure_local("the farm trust directory", &absolute.to_string_lossy())?;

    let acl = PrivateAcl::new(&user, &default_owner)?;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => ensure!(
            meta.is_dir(),
            "{} is not a folder; farm trust needs a private folder",
            dir.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
            create_directory(dir, &acl)?;
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", dir.display()));
        }
    }

    // Whatever created it, the folder that is there now must be plain and owned by this user. A
    // concurrent creator does not get to hand us a reparse point or another account's folder.
    ensure!(
        attributes(dir)? & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "{} is a reparse point (symbolic link or junction); farm trust needs a plain local folder",
        dir.display()
    );
    let actual = named_owner(dir)?;
    ensure!(
        user.equals(actual.as_ptr()) || default_owner.equals(actual.as_ptr()),
        "{} belongs to {}; farm trust needs a folder owned by this user ({}) or by this process's default owner ({})",
        dir.display(),
        actual.text(),
        user.text(),
        default_owner.text()
    );

    set_private_dir(dir, &acl)?;
    let handle = open_directory(dir)?;
    verify_handle(handle.as_raw_handle(), dir, &user, &default_owner, true)?;
    verify_local(dir, handle.as_raw_handle())
}

/// Take the store's exclusive lock without waiting. Held until the returned file is dropped.
pub fn lock(dir: &Path) -> Result<File> {
    let path = child(dir, super::LOCK_FILE)?;
    let user = Sid::current_user()?;
    let default_owner = Sid::token_owner()?;
    let acl = PrivateAcl::new(&user, &default_owner)?;
    let file = open_raw(
        &path,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        OPEN_ALWAYS,
        FILE_FLAG_OPEN_REPARSE_POINT,
        Some(&acl),
    )
    .with_context(|| format!("open the farm trust lock {}", path.display()))?;
    verify_handle(file.as_raw_handle(), &path, &user, &default_owner, false)?;

    let mut overlapped = OVERLAPPED::default();
    // SAFETY: LOCKFILE_* on a handle this process owns; the OVERLAPPED outlives the call.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if locked == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            bail!(
                "another ba-farm broker already uses {}; one identity has exactly one writer",
                dir.display()
            );
        }
        return Err(error).with_context(|| format!("lock {}", path.display()));
    }
    Ok(file)
}

/// Read a private file, or `None` when it does not exist yet.
pub fn read(dir: &Path, name: &str, max: usize) -> Result<Option<Vec<u8>>> {
    let path = child(dir, name)?;
    let user = Sid::current_user()?;
    let default_owner = Sid::token_owner()?;
    let file = match open_raw(
        &path,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT,
        None,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    verify_handle(file.as_raw_handle(), &path, &user, &default_owner, false)?;

    // The sealed key carries a DPAPI envelope, so the bound that counts is the plaintext one.
    let stored_limit = if is_key(name) {
        max.saturating_add(DPAPI_OVERHEAD)
    } else {
        max
    };
    let meta = file
        .metadata()
        .with_context(|| format!("inspect {}", path.display()))?;
    ensure!(
        meta.len() <= stored_limit as u64,
        "{} is larger than {stored_limit} bytes",
        path.display()
    );
    let mut bytes = Vec::with_capacity(meta.len().min(stored_limit as u64) as usize);
    (&file)
        .take(stored_limit as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    ensure!(
        bytes.len() <= stored_limit,
        "{} grew while it was read",
        path.display()
    );

    let bytes = restore_payload(name, bytes, &path)?;
    ensure!(
        bytes.len() <= max,
        "{} is larger than {max} bytes",
        path.display()
    );
    Ok(Some(bytes))
}

/// Write a private file through a synced temporary file and an atomic rename.
pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    write_file(dir, name, bytes, true)
}

/// Create a private file that must not exist yet.
pub fn create_new(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    write_file(dir, name, bytes, false)
}

/// A trust file name is one plain component, never a path that can escape the directory.
fn child(dir: &Path, name: &str) -> Result<PathBuf> {
    let mut parts = Path::new(name).components();
    ensure!(
        matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none(),
        "{name:?} is not a plain file name"
    );
    Ok(dir.join(name))
}

fn write_file(dir: &Path, name: &str, bytes: &[u8], replace: bool) -> Result<()> {
    let path = child(dir, name)?;
    let temp = dir.join(format!(".{name}.{}.tmp", hex::encode(crate::random::<8>())));
    let user = Sid::current_user()?;
    let default_owner = Sid::token_owner()?;
    let acl = PrivateAcl::new(&user, &default_owner)?;
    let payload = stored_payload(name, bytes)?;

    let written = (|| -> Result<()> {
        let mut file = open_raw(
            &temp,
            GENERIC_WRITE | FILE_READ_ATTRIBUTES,
            0,
            CREATE_NEW,
            FILE_FLAG_OPEN_REPARSE_POINT,
            Some(&acl),
        )
        .with_context(|| format!("create the temporary file {}", temp.display()))?;
        verify_handle(file.as_raw_handle(), &temp, &user, &default_owner, false)?;
        file.write_all(&payload)
            .with_context(|| format!("write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("flush {}", temp.display()))?;
        drop(file);
        move_into_place(&temp, &path, replace)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.with_context(|| format!("write {}", path.display()))
}

fn move_into_place(from: &Path, to: &Path, replace: bool) -> Result<()> {
    let source = wide(from)?;
    let destination = wide(to)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // SAFETY: MoveFileExW takes two NUL-terminated paths that outlive the call.
    let moved = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
    if moved == 0 {
        return Err(last(format!(
            "move {} into place as {}",
            from.display(),
            to.display()
        )));
    }
    Ok(())
}

/// Create a directory with the owner-only DACL already attached, so it never exists with weaker
/// inherited access.
fn create_directory(dir: &Path, acl: &PrivateAcl) -> Result<()> {
    let name = wide(dir)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: acl.descriptor(),
        bInheritHandle: 0,
    };
    // SAFETY: CreateDirectoryW takes a NUL-terminated path and a live descriptor.
    let created = unsafe { CreateDirectoryW(name.as_ptr(), &attributes) };
    if created == 0 {
        let error = io::Error::last_os_error();
        // A concurrent creator is fine: the caller verifies and re-applies the DACL afterwards.
        if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(error)
                .with_context(|| format!("create the farm trust directory {}", dir.display()));
        }
    }
    Ok(())
}

/// Replace the directory's DACL with the protected owner-only one. The owner is checked before
/// this runs and is never changed: a folder owned by another account is refused, not adopted.
fn set_private_dir(dir: &Path, acl: &PrivateAcl) -> Result<()> {
    let name = wide(dir)?;
    // SAFETY: SetNamedSecurityInfoW reads the live DACL for the duration of the call.
    let code = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl.dacl(),
            ptr::null(),
        )
    };
    check(code, format!("restrict {} to this user", dir.display()))
}

fn open_directory(dir: &Path) -> Result<File> {
    open_raw(
        dir,
        READ_CONTROL | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        None,
    )
    .with_context(|| format!("open the farm trust directory {}", dir.display()))
}

/// Open a path without ever following a reparse point. The caller validates the handle.
fn open_raw(
    path: &Path,
    access: u32,
    share: u32,
    disposition: u32,
    flags: u32,
    acl: Option<&PrivateAcl>,
) -> io::Result<File> {
    let name = wide(path)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: acl.map_or(ptr::null_mut(), PrivateAcl::descriptor),
        bInheritHandle: 0,
    };
    // SAFETY: CreateFileW takes a NUL-terminated path and a live SECURITY_ATTRIBUTES.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            share,
            &attributes,
            disposition,
            flags,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The handle came from a successful CreateFileW and is owned from here on.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// A trust object must be a single, plain, owner-only local object; anything else fails closed.
fn verify_handle(
    handle: HANDLE,
    path: &Path,
    user: &Sid,
    default_owner: &Sid,
    directory: bool,
) -> Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: info is a zeroed BY_HANDLE_FILE_INFORMATION this process owns.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(last(format!("inspect {}", path.display())));
    }
    ensure!(
        info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "{} is a reparse point (symbolic link or junction); farm trust needs a plain local object",
        path.display()
    );
    let is_directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    if directory && !is_directory {
        bail!(
            "{} is not a folder; farm trust needs a private folder",
            path.display()
        );
    }
    if !directory && is_directory {
        bail!(
            "{} is a folder, not the private file farm trust needs",
            path.display()
        );
    }
    ensure!(
        info.nNumberOfLinks == 1,
        "{} has {} hard links; farm trust needs an object with exactly one name",
        path.display(),
        info.nNumberOfLinks
    );
    verify_handle_acl(handle, path, user, default_owner)
}

fn verify_handle_acl(handle: HANDLE, path: &Path, user: &Sid, default_owner: &Sid) -> Result<()> {
    let mut owner: PSID = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: GetSecurityInfo fills out-parameters this function owns.
    let code = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    check(code, format!("read the security of {}", path.display()))?;
    let _descriptor = Local(descriptor);

    ensure!(
        !owner.is_null(),
        "{} has no owner; farm trust needs an object owned by this user",
        path.display()
    );
    ensure!(
        user.equals(owner) || default_owner.equals(owner),
        "{} belongs to {}; farm trust needs an object owned by this user ({}) or by this process's default owner ({})",
        path.display(),
        Sid::copy_from(owner)?.text(),
        user.text(),
        default_owner.text()
    );
    verify_dacl(dacl, path, user)
}

/// The DACL must name this user and nobody else, and must not hand access to descendants.
fn verify_dacl(dacl: *mut ACL, path: &Path, user: &Sid) -> Result<()> {
    ensure!(
        !dacl.is_null(),
        "{} has no access-control list; farm trust needs an explicit owner-only one",
        path.display()
    );
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: GetAclInformation writes into a sized ACL_SIZE_INFORMATION.
    let measured = unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast::<c_void>(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    if measured == 0 {
        return Err(last(format!(
            "read the access-control list of {}",
            path.display()
        )));
    }
    ensure!(
        info.AceCount > 0,
        "{} grants access to nobody; farm trust needs an entry for this user",
        path.display()
    );

    for index in 0..info.AceCount {
        let mut ace: *mut c_void = ptr::null_mut();
        // SAFETY: GetAce returns a pointer into the DACL, valid while it lives.
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
            return Err(last(format!(
                "read an entry of the access-control list of {}",
                path.display()
            )));
        }
        ensure!(
            !ace.is_null(),
            "{} has an empty access-control entry",
            path.display()
        );
        // SAFETY: GetAce checked the ACE size; the header is its first four bytes.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        ensure!(
            header.AceType == ACE_TYPE_ACCESS_ALLOWED,
            "{} has an access-control entry of type {}; farm trust allows only plain grants to this user",
            path.display(),
            header.AceType
        );
        ensure!(
            u32::from(header.AceFlags)
                & (INHERITED_ACE | INHERIT_ONLY_ACE | CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE)
                == 0,
            "{} has an inherited or inheritable access-control entry; farm trust needs an explicit, self-contained list",
            path.display()
        );
        ensure!(
            usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>(),
            "{} has a malformed access-control entry",
            path.display()
        );
        // SAFETY: The ACE type and size were checked before this cast.
        let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
        let trustee = ptr::addr_of!(allowed.SidStart).cast::<c_void>().cast_mut();
        // The ACE must hold the whole SID before it is copied out of the DACL.
        // SAFETY: the SID header is inside the checked ACE size.
        let sid_length = unsafe { GetLengthSid(trustee) } as usize;
        ensure!(
            sid_length >= 8 && sid_length <= usize::from(header.AceSize) - 8,
            "{} has an access-control entry with a malformed SID",
            path.display()
        );
        ensure!(
            user.equals(trustee),
            "{} grants access to {}; farm trust needs a list that names only this user ({})",
            path.display(),
            Sid::copy_from(trustee)?.text(),
            user.text()
        );
    }
    Ok(())
}

/// The owner of a path, read through the name (used before any handle exists).
fn named_owner(path: &Path) -> Result<Sid> {
    let name = wide(path)?;
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: GetNamedSecurityInfoW fills out-parameters and a descriptor we free.
    let code = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    check(code, format!("read the owner of {}", path.display()))?;
    let _descriptor = Local(descriptor);
    Sid::copy_from(owner)
}

/// Refuse a local-looking path whose root is a mapped network drive.
fn ensure_local(what: &str, path: &str) -> Result<()> {
    if root_is_remote(path)? {
        bail!("{what} {path} is on a network volume; farm trust needs private local storage");
    }
    Ok(())
}

/// Whether the drive or share behind an absolute DOS path is remote.
fn root_is_remote(path: &str) -> Result<bool> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    if path.starts_with(r"\\") || path.to_ascii_uppercase().starts_with(r"UNC\") {
        return Ok(true);
    }
    if path.len() >= 3 && path.as_bytes()[1] == b':' {
        let root = format!("{}:\\", &path[..2]);
        let root = wide(Path::new(&root))?;
        // SAFETY: root is NUL-terminated and outlives the call.
        let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
        ensure!(kind != 0, "cannot determine the volume type of {path}");
        return Ok(kind == DRIVE_REMOTE);
    }
    bail!("{path} is not an absolute Windows path")
}

/// The directory must resolve to a local volume, even when a junction or a mounted share is in the
/// way.
fn verify_local(dir: &Path, handle: HANDLE) -> Result<()> {
    let dos = final_path(handle, VOLUME_NAME_DOS)?;
    ensure_local("the farm trust directory", &dos)?;

    let nt = final_path(handle, VOLUME_NAME_NT)?.to_ascii_lowercase();
    // Redirector devices are network filesystems even when they appear under a local drive.
    let redirector = [
        r"\device\mup",
        r"\device\lanmanredirector",
        r"\device\webdavredirector",
        r"\device\nfsredirector",
    ]
    .iter()
    .any(|prefix| nt.starts_with(prefix));
    ensure!(
        !redirector,
        "{} resolves to the network volume {dos}; farm trust needs private local storage",
        dir.display()
    );
    Ok(())
}

fn final_path(handle: HANDLE, flags: u32) -> Result<String> {
    let mut buffer = vec![0u16; 512];
    let length = loop {
        // SAFETY: GetFinalPathNameByHandleW writes at most buffer.len() UTF-16 units.
        let length = unsafe {
            GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), buffer.len() as u32, flags)
        };
        if length == 0 {
            return Err(last("resolve the final path of the farm trust directory"));
        }
        if length as usize >= buffer.len() {
            buffer = vec![0u16; length as usize + 1];
            continue;
        }
        break length as usize;
    };
    Ok(String::from_utf16_lossy(&buffer[..length]))
}

fn attributes(path: &Path) -> Result<u32> {
    let name = wide(path)?;
    // SAFETY: name is NUL-terminated and outlives the call.
    let attributes = unsafe { GetFileAttributesW(name.as_ptr()) };
    // INVALID_FILE_ATTRIBUTES, not an error code.
    if attributes == u32::MAX {
        return Err(last(format!("inspect {}", path.display())));
    }
    Ok(attributes)
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} contains a NUL character", path.display()),
        ));
    }
    units.push(0);
    Ok(units)
}

fn last(what: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{what}: {}", io::Error::last_os_error())
}

fn check(code: u32, what: impl std::fmt::Display) -> Result<()> {
    if code == ERROR_SUCCESS {
        return Ok(());
    }
    Err(anyhow!(
        "{what}: {}",
        io::Error::from_raw_os_error(code as i32)
    ))
}

fn is_key(name: &str) -> bool {
    name == super::KEY_FILE
}

/// `identity.key` is sealed with user-scope DPAPI; everything else is stored as-is.
fn stored_payload(name: &str, plain: &[u8]) -> Result<Vec<u8>> {
    if !is_key(name) {
        return Ok(plain.to_vec());
    }
    let sealed = protect(plain)?;
    let mut payload = Vec::with_capacity(KEY_MAGIC.len() + sealed.len());
    payload.extend_from_slice(KEY_MAGIC);
    payload.extend_from_slice(&sealed);
    Ok(payload)
}

fn restore_payload(name: &str, payload: Vec<u8>, path: &Path) -> Result<Vec<u8>> {
    if !is_key(name) {
        return Ok(payload);
    }
    ensure!(
        payload.starts_with(KEY_MAGIC),
        "{} is not a DPAPI-protected identity key; refusing to guess at it",
        path.display()
    );
    unprotect(&payload[KEY_MAGIC.len()..], path)
}

fn protect(plain: &[u8]) -> Result<Vec<u8>> {
    let size = u32::try_from(plain.len())
        .map_err(|_| anyhow!("the identity key is too large for DPAPI"))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: size,
        pbData: plain.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: KEY_ENTROPY.len() as u32,
        pbData: KEY_ENTROPY.as_ptr().cast_mut(),
    };
    let mut sealed = CRYPT_INTEGER_BLOB::default();
    // SAFETY: The DPAPI blobs borrow plain and KEY_ENTROPY for the call.
    let ok = unsafe {
        CryptProtectData(
            &input,
            ptr::null(),
            &entropy,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut sealed,
        )
    };
    if ok == 0 {
        return Err(last(
            "seal the identity key with this Windows user's DPAPI key",
        ));
    }
    let _sealed = Local(sealed.pbData.cast::<c_void>());
    ensure!(
        !sealed.pbData.is_null() && sealed.cbData > 0,
        "DPAPI returned an empty sealed identity key"
    );
    // SAFETY: DPAPI returned a buffer of cbData bytes that we copy before freeing.
    let bytes = unsafe { slice::from_raw_parts(sealed.pbData, sealed.cbData as usize) };
    Ok(bytes.to_vec())
}

fn unprotect(sealed: &[u8], path: &Path) -> Result<Vec<u8>> {
    ensure!(
        !sealed.is_empty(),
        "{} holds an empty DPAPI payload",
        path.display()
    );
    let size = u32::try_from(sealed.len()).map_err(|_| {
        anyhow!(
            "{} holds a DPAPI payload too large to unseal",
            path.display()
        )
    })?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: size,
        pbData: sealed.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: KEY_ENTROPY.len() as u32,
        pbData: KEY_ENTROPY.as_ptr().cast_mut(),
    };
    let mut plain = CRYPT_INTEGER_BLOB::default();
    let mut description: *mut u16 = ptr::null_mut();
    // SAFETY: The sealed blob is borrowed for the call; the outputs are ours.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            &mut description,
            &entropy,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut plain,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).with_context(|| {
            format!(
                "unseal the identity key in {} with this Windows user's DPAPI key; farm trust will not replace an identity it cannot read",
                path.display()
            )
        });
    }
    let _description = Local(description.cast::<c_void>());
    let _plain = Local(plain.pbData.cast::<c_void>());
    ensure!(
        !plain.pbData.is_null() && plain.cbData > 0,
        "DPAPI returned an empty identity key"
    );
    // SAFETY: DPAPI returned cbData bytes in a buffer that outlives the copy.
    let bytes = unsafe { slice::from_raw_parts(plain.pbData, plain.cbData as usize) };
    Ok(bytes.to_vec())
}

/// An owned copy of a SID, kept DWORD aligned for the security APIs.
struct Sid {
    words: Vec<u32>,
}

impl Sid {
    /// The SID of the account this process runs as (`TokenUser`).
    fn current_user() -> Result<Self> {
        Self::token_sid(TokenUser)
    }

    /// The SID Windows assigns as default owner for objects this process creates (`TokenOwner`).
    ///
    /// An elevated token's default owner is BUILTIN\Administrators, not the user SID. The store
    /// still grants only the user SID; this owner is accepted because Windows assigns it.
    fn token_owner() -> Result<Self> {
        Self::token_sid(TokenOwner)
    }

    fn token_sid(class: TOKEN_INFORMATION_CLASS) -> Result<Self> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: token is an out-parameter; GetCurrentProcess needs no rights.
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 {
            return Err(last("open this process's security token"));
        }
        let token = Handle(token);

        let mut needed = 0u32;
        // The measuring call always fails and fills in the required length.
        // SAFETY: A zero-length query only writes the required size into needed.
        let _ = unsafe { GetTokenInformation(token.0, class, ptr::null_mut(), 0, &mut needed) };
        ensure!(
            needed as usize >= size_of::<TOKEN_USER>(),
            "the process token reports no SID"
        );
        // The token structures hold a pointer, so the buffer must be pointer aligned too.
        let mut buffer: Vec<u64> = vec![0; (needed as usize).div_ceil(8)];
        // SAFETY: buffer is pointer aligned and needed bytes long.
        let read = unsafe {
            GetTokenInformation(
                token.0,
                class,
                buffer.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        };
        if read == 0 {
            return Err(last("read a process token SID"));
        }
        // SAFETY: The token API filled the requested structure at a pointer-aligned address.
        let psid = if class == TokenUser {
            unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        } else {
            unsafe { (*buffer.as_ptr().cast::<TOKEN_OWNER>()).Owner }
        };
        Self::copy_from(psid)
    }
    fn copy_from(sid: PSID) -> Result<Self> {
        ensure!(!sid.is_null(), "a security principal has no SID");
        // SAFETY: sid is a valid SID owned by the caller, as every caller ensures.
        let length = unsafe { GetLengthSid(sid) } as usize;
        ensure!(length >= 8, "a SID is only {length} bytes long");
        let mut words: Vec<u32> = vec![0; length.div_ceil(4)];
        // SAFETY: words is at least length bytes and sid is a valid SID.
        let copied = unsafe { CopySid(length as u32, words.as_mut_ptr().cast::<c_void>(), sid) };
        if copied == 0 {
            return Err(last("copy a SID"));
        }
        Ok(Self { words })
    }

    fn as_ptr(&self) -> PSID {
        self.words.as_ptr().cast::<c_void>().cast_mut()
    }

    fn equals(&self, other: PSID) -> bool {
        // SAFETY: Both SIDs are live copies owned by this process.
        (unsafe { EqualSid(self.as_ptr(), other) }) != 0
    }

    fn text(&self) -> String {
        let mut raw: *mut u16 = ptr::null_mut();
        // SAFETY: The SID is valid and raw receives a LocalAlloc string we free.
        let converted = unsafe { ConvertSidToStringSidW(self.as_ptr(), &mut raw) };
        if converted == 0 || raw.is_null() {
            return "an unknown security principal".to_owned();
        }
        let text = raw.cast::<u16>();
        let _raw = Local(raw.cast::<c_void>());
        let mut length = 0;
        // SAFETY: raw is NUL-terminated and checked to be non-null.
        while length < MAX_SID_TEXT && unsafe { *text.add(length) } != 0 {
            length += 1;
        }
        // SAFETY: text holds length UTF-16 units before the terminating NUL.
        String::from_utf16_lossy(unsafe { slice::from_raw_parts(text, length) })
    }
}

/// The owner-only security descriptor handed to object creation calls.
struct PrivateAcl {
    acl: Vec<u32>,
    descriptor: Vec<u32>,
}

impl PrivateAcl {
    fn new(user: &Sid, owner: &Sid) -> Result<Self> {
        // SAFETY: user.as_ptr is a valid SID for the lifetime of self.
        let sid_length = unsafe { GetLengthSid(user.as_ptr()) } as usize;
        ensure!(sid_length >= 8, "the current user SID is malformed");

        // `ACCESS_ALLOWED_ACE` already counts the first DWORD of the SID.
        let acl_bytes =
            size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + sid_length;
        let mut acl: Vec<u32> = vec![0; acl_bytes.div_ceil(4)];
        let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
        // SAFETY: acl has room for the ACE and its header was initialized.
        let initialized = unsafe { InitializeAcl(acl_ptr, acl_bytes as u32, ACL_REVISION) };
        if initialized == 0 {
            return Err(last("initialize the private access-control list"));
        }
        // SAFETY: acl is initialized and large enough for this user SID.
        let added = unsafe {
            AddAccessAllowedAceEx(acl_ptr, ACL_REVISION, 0, PRIVATE_ACCESS, user.as_ptr())
        };
        if added == 0 {
            return Err(last(
                "grant this user full control of the private trust store",
            ));
        }

        // Build the descriptor in absolute form and let Windows lay out the self-relative copy
        // that object creation and `SECURITY_ATTRIBUTES` expect.
        let mut absolute = SECURITY_DESCRIPTOR::default();
        let absolute_ptr = (&mut absolute as *mut SECURITY_DESCRIPTOR).cast::<c_void>();
        // SAFETY: absolute is a writable SECURITY_DESCRIPTOR owned here.
        if unsafe { InitializeSecurityDescriptor(absolute_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0
        {
            return Err(last("initialize the private security descriptor"));
        }
        // SAFETY: The descriptor and both copied SIDs outlive the call.
        if unsafe { SetSecurityDescriptorOwner(absolute_ptr, owner.as_ptr(), 0) } == 0 {
            return Err(last("set the owner of the private security descriptor"));
        }
        // SAFETY: The ACL is initialized and outlives the descriptor.
        if unsafe { SetSecurityDescriptorDacl(absolute_ptr, 1, acl_ptr, 0) } == 0 {
            return Err(last(
                "set the access-control list of the private security descriptor",
            ));
        }
        // SAFETY: The descriptor was initialized by the call above.
        let protected = unsafe {
            SetSecurityDescriptorControl(absolute_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
        };
        if protected == 0 {
            return Err(last(
                "protect the private security descriptor from inheritance",
            ));
        }

        let mut needed = 0u32;
        // The measuring call always fails and fills in the required length.
        // SAFETY: A null probe only writes the required length into needed.
        let _ = unsafe { MakeSelfRelativeSD(absolute_ptr, ptr::null_mut(), &mut needed) };
        ensure!(
            needed as usize >= size_of::<SECURITY_DESCRIPTOR>(),
            "the private security descriptor reports no size"
        );
        let mut descriptor: Vec<u32> = vec![0; (needed as usize).div_ceil(4)];
        // SAFETY: descriptor has room for needed bytes; absolute is valid.
        let converted = unsafe {
            MakeSelfRelativeSD(
                absolute_ptr,
                descriptor.as_mut_ptr().cast::<c_void>(),
                &mut needed,
            )
        };
        if converted == 0 {
            return Err(last("convert the private security descriptor"));
        }

        Ok(Self { acl, descriptor })
    }

    fn dacl(&self) -> *const ACL {
        self.acl.as_ptr().cast::<ACL>()
    }

    fn descriptor(&self) -> PSECURITY_DESCRIPTOR {
        self.descriptor.as_ptr().cast::<c_void>().cast_mut()
    }
}

/// Closes a token handle exactly once.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: The handle is owned by this guard and closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Frees a `LocalAlloc` buffer returned by the security and DPAPI APIs.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: The pointer came from LocalAlloc and is freed exactly once.
            unsafe { LocalFree(self.0) };
        }
    }
}
