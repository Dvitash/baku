//! macOS farm identity in the user Keychain.
//!
//! The endpoint secret never touches disk. Next to the trust store this module keeps only a
//! random, non-secret installation marker (`identity.id`); the Ed25519 key itself is a
//! generic-password item in the user's login Keychain. The item's account is derived from that
//! marker plus the canonical trust directory, so a copied config cannot borrow the original
//! key, two roots never share one, and reusing a path after deletion starts a distinct identity.
//!
//! An identity that is already expected is never replaced or regenerated: a missing, unreadable
//! or malformed Keychain item is an error. Only a directory with neither a marker nor a trust
//! store creates a key.
//!
//! Only the public Security.framework and CoreFoundation C APIs are used, never the `security`
//! command. The item is an ordinary login-Keychain entry: it belongs to this macOS user's
//! Keychain, other applications stay subject to the item's access control (normally a user
//! approval), and nothing is synced through iCloud because synchronizable items are neither
//! requested nor created. Access requires the login Keychain to be unlocked; a locked Keychain
//! fails closed instead of falling back to another store.

use std::ffi::{CStr, CString, c_char, c_void};
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use iroh::SecretKey;

/// Random installation marker stored next to the trust state. It is not a secret: it binds the
/// Keychain item to this exact installation so a copied or rebuilt config is never silently
/// adopted.
const MARKER_FILE: &str = "identity.id";
const MARKER_MAGIC: &[u8] = b"baku.farm.identity-marker.v1\n";
const MARKER_LEN: usize = 16;
const MAX_MARKER_BYTES: usize = MARKER_MAGIC.len() + 2 * MARKER_LEN + 1;

/// Keychain item that holds the endpoint secret.
///
/// The item deliberately omits `kSecAttrSynchronizable` (nothing is synced through iCloud) and
/// `kSecUseDataProtectionKeychain` (macOS requires an application entitlement for that keychain,
/// which an unsigned development build lacks). A file-based login-Keychain item belongs to this
/// user, and other applications remain subject to its access control.
const SERVICE: &str = "baku.farm.identity.v1";
const LABEL: &str = "Baku render farm identity";
const DESCRIPTION: &str = "Ed25519 endpoint identity of the Baku render farm";

/// The secret's Keychain payload: magic, 32-byte Ed25519 seed and a SHA-256 checksum. The shape
/// matches the platform key file, so a truncated or foreign item is detected before it reaches
/// Ed25519.
const PAYLOAD_MAGIC: &[u8] = b"baku.farm.keychain-key.v1\n";
const SECRET_LEN: usize = 32;
const CHECKSUM_LEN: usize = 32;
const PAYLOAD_LEN: usize = SECRET_LEN + CHECKSUM_LEN;
const MAX_PAYLOAD_BYTES: usize = PAYLOAD_MAGIC.len() + PAYLOAD_LEN;

/// Domain separator for the account derivation; bump if the hashed layout ever changes.
const ACCOUNT_DOMAIN: &[u8] = b"baku/farm/keychain-account/v1\0";

/// Load this installation's endpoint key from the user Keychain, or create it on a fresh install.
///
/// The caller has already prepared and locked `dir`. This function never writes the secret to the
/// directory: it writes at most the installation marker, and only when no identity exists yet.
pub(super) fn load_or_create_key(dir: &Path) -> Result<SecretKey> {
    let marker_path = dir.join(MARKER_FILE);
    let marker =
        match super::secure::read(dir, MARKER_FILE, MAX_MARKER_BYTES)
            .with_context(|| format!("read the farm identity marker {}", marker_path.display()))?
        {
            Some(bytes) => Some(parse_marker(&bytes).with_context(|| {
                format!("{} is not a farm identity marker", marker_path.display())
            })?),
            None => None,
        };
    let has_store = present(dir, super::STATE_FILE)?;
    ensure!(
        !present(dir, super::KEY_FILE)?,
        "{} is a plaintext identity key; macOS keeps the farm identity in the user Keychain. \
         Move that file away (another platform's installation may still need it) and pair again",
        dir.join(super::KEY_FILE).display()
    );

    let Some(marker) = marker else {
        ensure!(
            !has_store,
            "{} exists but the Keychain identity marker {} is missing; refusing to create a new \
             farm identity for an existing trust store",
            dir.join(super::STATE_FILE).display(),
            marker_path.display()
        );
        return create(dir);
    };

    let account = account_for(&marker, dir)?;
    match read_item(&account)? {
        Some(payload) => parse_item(&payload, &account),
        None => {
            // Either the item was deleted or this config was copied without its key. Both are
            // real identity losses; generating a new key would silently drop every grant.
            let state = if has_store {
                "the trust store exists"
            } else {
                "the identity marker exists"
            };
            bail!(
                "the farm identity is missing from the user Keychain (account {account}) while \
                 {state}; refusing to generate a new key. Restore the Keychain item, or \
                 deliberately remove {} to start over",
                dir.display()
            )
        }
    }
}

/// Create the first identity for a directory that has neither a marker nor a trust store.
fn create(dir: &Path) -> Result<SecretKey> {
    let marker = crate::random::<MARKER_LEN>();
    super::secure::create_new(dir, MARKER_FILE, &encode_marker(&marker))
        .with_context(|| format!("create the farm identity marker in {}", dir.display()))?;

    let account = match account_for(&marker, dir) {
        Ok(account) => account,
        Err(error) => return abandon(dir, error),
    };
    // With a fresh random marker an item cannot exist yet; an item that appears anyway was bound
    // to this same marker by a concurrent writer and is the identity to use.
    let existing = match read_item(&account) {
        Ok(existing) => existing,
        Err(error) => return abandon(dir, error),
    };
    if let Some(payload) = existing {
        return parse_item(&payload, &account);
    }

    let key = SecretKey::generate();
    let payload = encode_payload(&key);
    match add_item(&account, &payload) {
        Ok(Added::Stored) => {}
        Ok(Added::Duplicate) => {
            // Someone created the item between the read and the add. It exists now, so the marker
            // stays even if the item turns out to be unusable.
            let existing = read_item(&account)?.ok_or_else(|| {
                anyhow!(
                    "the user Keychain reports a duplicate farm identity (account {account}) but \
                     returns no item"
                )
            })?;
            return parse_item(&existing, &account);
        }
        Err(error) => return abandon(dir, error),
    }

    // From here on the item exists. A failure keeps the marker so the next run reports the
    // damaged identity instead of generating a different key.
    let stored = read_item(&account)?.ok_or_else(|| {
        anyhow!("the farm identity Keychain item (account {account}) vanished after it was written")
    })?;
    ensure!(
        stored == payload,
        "the farm identity Keychain item (account {account}) does not hold the key that was just \
         written; refusing to continue"
    );
    parse_item(&stored, &account)
}

/// Drop the marker this call created after a failure that stored nothing, so a transient error
/// does not leave a half-created installation that could never succeed. Nothing was ever stored,
/// so no identity is replaced or orphaned.
fn abandon<T>(dir: &Path, error: anyhow::Error) -> Result<T> {
    let _ = std::fs::remove_file(dir.join(MARKER_FILE));
    Err(error)
}

/// A trust file exists. Read errors other than absence fail closed.
fn present(dir: &Path, name: &str) -> Result<bool> {
    match std::fs::symlink_metadata(dir.join(name)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspect {}", dir.join(name).display())),
    }
}

fn encode_marker(marker: &[u8; MARKER_LEN]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(MAX_MARKER_BYTES);
    bytes.extend_from_slice(MARKER_MAGIC);
    bytes.extend_from_slice(hex::encode(marker).as_bytes());
    bytes.push(b'\n');
    bytes
}

fn parse_marker(bytes: &[u8]) -> Result<[u8; MARKER_LEN]> {
    ensure!(
        bytes.len() == MAX_MARKER_BYTES,
        "the identity marker has {} bytes, expected {MAX_MARKER_BYTES}",
        bytes.len()
    );
    ensure!(
        bytes.starts_with(MARKER_MAGIC),
        "the identity marker has a foreign header"
    );
    ensure!(
        bytes.last() == Some(&b'\n'),
        "the identity marker is not newline-terminated"
    );
    let text = &bytes[MARKER_MAGIC.len()..MAX_MARKER_BYTES - 1];
    let decoded = hex::decode(text).map_err(|_| anyhow!("the identity marker is not hex"))?;
    decoded
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("the identity marker is truncated"))
}

fn encode_payload(key: &SecretKey) -> Vec<u8> {
    let secret = key.to_bytes();
    let mut bytes = Vec::with_capacity(MAX_PAYLOAD_BYTES);
    bytes.extend_from_slice(PAYLOAD_MAGIC);
    bytes.extend_from_slice(&secret);
    let checksum = crate::sha256(&bytes);
    bytes.extend_from_slice(&checksum);
    bytes
}

fn parse_payload(bytes: &[u8]) -> Result<SecretKey> {
    ensure!(
        bytes.len() == MAX_PAYLOAD_BYTES,
        "the Keychain identity holds {} bytes, expected {MAX_PAYLOAD_BYTES}",
        bytes.len()
    );
    ensure!(
        bytes.starts_with(PAYLOAD_MAGIC),
        "the Keychain identity has a foreign header"
    );
    let (body, checksum) = bytes.split_at(PAYLOAD_MAGIC.len() + SECRET_LEN);
    let checksum: &[u8; CHECKSUM_LEN] = checksum
        .try_into()
        .map_err(|_| anyhow!("the Keychain identity has no checksum"))?;
    ensure!(
        crate::sha256(body) == *checksum,
        "the Keychain identity is corrupt (checksum mismatch)"
    );
    let secret: [u8; SECRET_LEN] = body[PAYLOAD_MAGIC.len()..]
        .try_into()
        .map_err(|_| anyhow!("the Keychain identity is truncated"))?;
    Ok(SecretKey::from_bytes(&secret))
}

fn parse_item(payload: &[u8], account: &str) -> Result<SecretKey> {
    parse_payload(payload).with_context(|| {
        format!(
            "the farm identity Keychain item (account {account}) is malformed; restore the \
             original item rather than replacing it"
        )
    })
}

/// The Keychain account: this installation marker plus the canonical directory. The path is
/// hashed, not stored, and keeps two roots (or a copy at another path) from sharing a key.
fn account_for(marker: &[u8; MARKER_LEN], dir: &Path) -> Result<String> {
    let canonical = std::fs::canonicalize(dir)
        .with_context(|| format!("resolve the farm trust directory {}", dir.display()))?;
    let mut input =
        Vec::with_capacity(ACCOUNT_DOMAIN.len() + MARKER_LEN + canonical.as_os_str().len());
    input.extend_from_slice(ACCOUNT_DOMAIN);
    input.extend_from_slice(marker);
    input.extend_from_slice(canonical.as_os_str().as_encoded_bytes());
    let digest = crate::sha256(&input);
    Ok(format!(
        "v1.{}.{}",
        hex::encode(marker),
        hex::encode(&digest[..16])
    ))
}

/// Read the item for `account`, or `None` when it does not exist. Every other Keychain status is
/// an error, so a locked or denied Keychain is never mistaken for a fresh installation.
fn read_item(account: &str) -> Result<Option<Vec<u8>>> {
    // SAFETY: framework constants are immutable pointers valid for the process lifetime.
    let (class, generic, service_key, account_key, limit_key, limit_one, return_data, yes) = unsafe {
        (
            kSecClass,
            kSecClassGenericPassword,
            kSecAttrService,
            kSecAttrAccount,
            kSecMatchLimit,
            kSecMatchLimitOne,
            kSecReturnData,
            kCFBooleanTrue,
        )
    };
    let mut dict = Dictionary::new();
    dict.push_owned(service_key, cf_string(SERVICE)?);
    dict.push_owned(account_key, cf_string(account)?);
    dict.push(class, generic);
    dict.push(limit_key, limit_one);
    dict.push(return_data, yes);
    let query = dict.build()?;

    let mut result: CfRef = std::ptr::null();
    // SAFETY: `query` is a dictionary with a class attribute and a valid out pointer.
    let status = unsafe { SecItemCopyMatching(query.raw(), &mut result) };
    if status == ERR_ITEM_NOT_FOUND {
        return Ok(None);
    }
    if status != STATUS_SUCCESS {
        return Err(item_error(
            "read the farm identity from the user Keychain",
            status,
        ));
    }

    // SAFETY: a successful copy returns a retained value this guard owns and releases.
    let value = unsafe { Cf::adopt(result, "read the farm identity from the user Keychain") }?;
    // SAFETY: both calls take the live value returned above.
    let is_data = unsafe { CFGetTypeID(value.raw()) == CFDataGetTypeID() };
    ensure!(
        is_data,
        "the farm identity Keychain item does not hold data; refusing to use it"
    );
    // SAFETY: the value is CFData, so its length and byte pointer are valid while `value` lives.
    let length = unsafe { CFDataGetLength(value.raw()) };
    let length = usize::try_from(length)
        .ok()
        .filter(|length| (1..=MAX_PAYLOAD_BYTES).contains(length))
        .ok_or_else(|| {
            anyhow!("the farm identity Keychain item has an invalid length; refusing to use it")
        })?;
    // SAFETY: nonzero length was checked, so the pointer addresses `length` bytes.
    let source = unsafe { CFDataGetBytePtr(value.raw()) };
    ensure!(
        !source.is_null(),
        "the farm identity Keychain item has no bytes"
    );
    let mut bytes = vec![0u8; length];
    // SAFETY: `source` addresses `length` initialized bytes and `bytes` has room for them.
    unsafe { std::ptr::copy_nonoverlapping(source, bytes.as_mut_ptr(), length) };
    Ok(Some(bytes))
}

enum Added {
    Stored,
    Duplicate,
}

/// Add a new item. `Duplicate` is reported separately so an existing identity is never
/// overwritten.
fn add_item(account: &str, payload: &[u8]) -> Result<Added> {
    // SAFETY: framework constants are immutable pointers valid for the process lifetime.
    let (class, generic, service_key, account_key, label_key, description_key, value_key) = unsafe {
        (
            kSecClass,
            kSecClassGenericPassword,
            kSecAttrService,
            kSecAttrAccount,
            kSecAttrLabel,
            kSecAttrDescription,
            kSecValueData,
        )
    };
    let mut dict = Dictionary::new();
    dict.push_owned(service_key, cf_string(SERVICE)?);
    dict.push_owned(account_key, cf_string(account)?);
    dict.push_owned(label_key, cf_string(LABEL)?);
    dict.push_owned(description_key, cf_string(DESCRIPTION)?);
    dict.push_owned(value_key, cf_data(payload)?);
    dict.push(class, generic);
    let attributes = dict.build()?;

    // SAFETY: a dictionary with the class, service, account and value; a NULL result is allowed.
    let status = unsafe { SecItemAdd(attributes.raw(), std::ptr::null_mut()) };
    match status {
        STATUS_SUCCESS => Ok(Added::Stored),
        ERR_DUPLICATE_ITEM => Ok(Added::Duplicate),
        _ => Err(item_error(
            "store the farm identity in the user Keychain",
            status,
        )),
    }
}

fn item_error(action: &str, status: OsStatus) -> anyhow::Error {
    let message = status_text(status);
    match status {
        ERR_INTERACTION_NOT_ALLOWED => anyhow!(
            "{action}: the user Keychain is locked or no user session can approve access \
             ({message}); unlock the login Keychain and retry"
        ),
        ERR_USER_CANCELED | ERR_AUTH_FAILED => anyhow!(
            "{action}: Keychain access was denied ({message}); allow this application to read the \
             Baku farm identity"
        ),
        _ => anyhow!("{action}: {message}"),
    }
}

fn status_text(status: OsStatus) -> String {
    // SAFETY: a status is any OSStatus; the call returns a retained string or NULL.
    let message = unsafe { SecCopyErrorMessageString(status, std::ptr::null_mut()) };
    let Ok(message) = (unsafe { Cf::adopt(message, "describe a Keychain error") }) else {
        return format!("unexpected Keychain error {status}");
    };
    // SAFETY: `message` is a live CFString owned by this scope.
    match unsafe { cf_string_text(message.raw()) } {
        Some(text) => format!("{text} (OSStatus {status})"),
        None => format!("unexpected Keychain error {status}"),
    }
}

/// Copies a CFString into an owned Rust string, or `None` when it cannot be represented.
///
/// # Safety
///
/// `string` must be a live `CFString` for the duration of the call.
unsafe fn cf_string_text(string: CFStringRef) -> Option<String> {
    // SAFETY: guaranteed by the caller; all pointers stay inside this scope.
    unsafe {
        let length = CFStringGetLength(string);
        let capacity = CFStringGetMaximumSizeForEncoding(length, UTF8) + 1;
        let capacity = usize::try_from(capacity).ok()?;
        let mut buffer = vec![0u8; capacity];
        let converted = CFStringGetCString(
            string,
            buffer.as_mut_ptr().cast(),
            capacity as CfIndex,
            UTF8,
        );
        if converted == 0 {
            return None;
        }
        Some(
            CStr::from_bytes_until_nul(&buffer)
                .ok()?
                .to_string_lossy()
                .into_owned(),
        )
    }
}

fn cf_string(text: &str) -> Result<Cf> {
    let text =
        CString::new(text).map_err(|_| anyhow!("a Keychain attribute contains a NUL byte"))?;
    // SAFETY: a NUL-terminated C string and the UTF-8 encoding constant.
    let value = unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) };
    // SAFETY: a create function returns a retained value this guard owns.
    unsafe { Cf::adopt(value, "create a Keychain attribute string") }
}

fn cf_data(bytes: &[u8]) -> Result<Cf> {
    let length = CfIndex::try_from(bytes.len()).context("the identity payload is too large")?;
    // SAFETY: `bytes` is valid for `length` bytes and CoreFoundation copies the contents.
    let value = unsafe { CFDataCreate(std::ptr::null(), bytes.as_ptr(), length) };
    // SAFETY: a create function returns a retained value this guard owns.
    unsafe { Cf::adopt(value, "create a Keychain data value") }
}

/// A retained CoreFoundation value. Construct only through [`Cf::adopt`], which takes ownership
/// of one reference; borrowed framework constants must never be wrapped.
struct Cf(CfRef);

impl Cf {
    /// # Safety
    ///
    /// `value` must be either null or a live object that this scope owns one reference to.
    unsafe fn adopt(value: CfRef, what: &str) -> Result<Self> {
        if value.is_null() {
            bail!("{what}: CoreFoundation returned no value");
        }
        Ok(Self(value))
    }

    fn raw(&self) -> CfRef {
        self.0
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this guard owns exactly one reference to the object.
            unsafe { CFRelease(self.0) };
        }
    }
}

/// A `CFDictionary` under construction. Created values are kept alive here until the dictionary
/// has retained them.
struct Dictionary {
    keys: Vec<CfRef>,
    values: Vec<CfRef>,
    _owned: Vec<Cf>,
}

impl Dictionary {
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            values: Vec::new(),
            _owned: Vec::new(),
        }
    }

    /// A borrowed framework constant, such as `kSecClassGenericPassword`.
    fn push(&mut self, key: CFStringRef, value: CfRef) {
        self.keys.push(key);
        self.values.push(value);
    }

    fn push_owned(&mut self, key: CFStringRef, value: Cf) {
        self.keys.push(key);
        self.values.push(value.raw());
        self._owned.push(value);
    }

    fn build(&self) -> Result<Cf> {
        let count = CfIndex::try_from(self.keys.len()).context("too many Keychain attributes")?;
        ensure!(
            count > 0,
            "a Keychain dictionary needs at least one attribute"
        );
        // SAFETY: `keys` and `values` hold the same number of entries; CoreFoundation retains
        // both through the type callbacks, and `_owned` keeps created values alive past this call.
        let dictionary = unsafe {
            CFDictionaryCreate(
                std::ptr::null(),
                self.keys.as_ptr(),
                self.values.as_ptr(),
                count,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        };
        // SAFETY: a create function returns a retained value this guard owns.
        unsafe { Cf::adopt(dictionary, "create a Keychain dictionary") }
    }
}

type OsStatus = i32;
type CfRef = *const c_void;
type CFStringRef = CfRef;
type CfIndex = isize;

const STATUS_SUCCESS: OsStatus = 0;
const ERR_ITEM_NOT_FOUND: OsStatus = -25300;
const ERR_DUPLICATE_ITEM: OsStatus = -25299;
const ERR_AUTH_FAILED: OsStatus = -25293;
const ERR_INTERACTION_NOT_ALLOWED: OsStatus = -25308;
const ERR_USER_CANCELED: OsStatus = -128;

const UTF8: u32 = 0x0800_0100;

/// `CFDictionaryKeyCallBacks`. Only the real type callbacks are used; the fields are declared
/// so their layout matches the C struct.
#[repr(C)]
struct DictionaryKeyCallbacks {
    version: CfIndex,
    retain: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void, *const c_void)>,
    describe: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
    equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
    hash: Option<unsafe extern "C" fn(*const c_void) -> usize>,
}

/// `CFDictionaryValueCallBacks`: values are not hashed, so this struct is one field shorter.
#[repr(C)]
struct DictionaryValueCallbacks {
    version: CfIndex,
    retain: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void, *const c_void)>,
    describe: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
    equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
}

// Every symbol below has been public since macOS 10.6 (Security.framework item API) or 10.3
// (CoreFoundation strings and dictionaries), older than any Baku deployment target.
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(
        allocator: CfRef,
        text: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetLength(string: CFStringRef) -> CfIndex;
    fn CFStringGetMaximumSizeForEncoding(length: CfIndex, encoding: u32) -> CfIndex;
    fn CFStringGetCString(
        string: CFStringRef,
        buffer: *mut c_char,
        capacity: CfIndex,
        encoding: u32,
    ) -> u8;
    fn CFDataCreate(allocator: CfRef, bytes: *const u8, length: CfIndex) -> CfRef;
    fn CFDataGetLength(data: CfRef) -> CfIndex;
    fn CFDataGetBytePtr(data: CfRef) -> *const u8;
    fn CFDataGetTypeID() -> usize;
    fn CFGetTypeID(value: CfRef) -> usize;
    fn CFDictionaryCreate(
        allocator: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        count: CfIndex,
        key_callbacks: *const DictionaryKeyCallbacks,
        value_callbacks: *const DictionaryValueCallbacks,
    ) -> CfRef;
    fn CFRelease(value: CfRef);

    static kCFBooleanTrue: CfRef;
    static kCFTypeDictionaryKeyCallBacks: DictionaryKeyCallbacks;
    static kCFTypeDictionaryValueCallBacks: DictionaryValueCallbacks;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecItemAdd(attributes: CfRef, result: *mut CfRef) -> OsStatus;
    fn SecItemCopyMatching(query: CfRef, result: *mut CfRef) -> OsStatus;
    #[cfg(test)]
    fn SecItemDelete(query: CfRef) -> OsStatus;
    fn SecCopyErrorMessageString(status: OsStatus, reserved: *mut c_void) -> CFStringRef;

    static kSecClass: CFStringRef;
    static kSecClassGenericPassword: CFStringRef;
    static kSecAttrService: CFStringRef;
    static kSecAttrAccount: CFStringRef;
    static kSecAttrLabel: CFStringRef;
    static kSecAttrDescription: CFStringRef;
    static kSecMatchLimit: CFStringRef;
    static kSecMatchLimitOne: CFStringRef;
    static kSecReturnData: CFStringRef;
    static kSecValueData: CFStringRef;
}

#[cfg(test)]
fn delete_item_for_test(account: &str) -> Result<()> {
    // SAFETY: framework constants are immutable pointers valid for the process lifetime.
    let (class, generic, service_key, account_key) = unsafe {
        (
            kSecClass,
            kSecClassGenericPassword,
            kSecAttrService,
            kSecAttrAccount,
        )
    };
    let mut dict = Dictionary::new();
    dict.push_owned(service_key, cf_string(SERVICE)?);
    dict.push_owned(account_key, cf_string(account)?);
    dict.push(class, generic);
    let query = dict.build()?;
    // SAFETY: a dictionary that identifies exactly the test item.
    let status = unsafe { SecItemDelete(query.raw()) };
    if status == STATUS_SUCCESS || status == ERR_ITEM_NOT_FOUND {
        Ok(())
    } else {
        Err(item_error("delete a test farm identity", status))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        MARKER_LEN, MARKER_MAGIC, MAX_MARKER_BYTES, account_for, encode_marker, parse_marker,
    };

    fn marker(byte: u8) -> [u8; MARKER_LEN] {
        [byte; MARKER_LEN]
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "keychain-{name}-{}",
                hex::encode(crate::random::<8>())
            ));
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    #[test]
    fn marker_roundtrip() {
        let id = marker(0x5a);
        assert_eq!(parse_marker(&encode_marker(&id)).unwrap(), id);
    }

    #[test]
    fn marker_rejects_malformed_bytes() {
        let good = encode_marker(&marker(1));
        assert!(parse_marker(&[]).is_err());
        assert!(parse_marker(&good[..good.len() - 1]).is_err());
        let mut foreign = good.clone();
        foreign[0] = b'x';
        assert!(parse_marker(&foreign).is_err());
        let mut not_hex = good;
        not_hex[MARKER_MAGIC.len()] = b'z';
        assert!(parse_marker(&not_hex).is_err());
        assert_eq!(encode_marker(&marker(1)).len(), MAX_MARKER_BYTES);
    }

    #[test]
    fn account_binds_marker_and_directory() {
        let first = scratch("account-a");
        let second = scratch("account-b");
        let one = account_for(&marker(1), &first).unwrap();
        let same = account_for(&marker(1), &first).unwrap();
        let other_marker = account_for(&marker(2), &first).unwrap();
        let other_dir = account_for(&marker(1), &second).unwrap();
        assert_eq!(one, same);
        assert_ne!(one, other_marker);
        assert_ne!(one, other_dir);
        assert!(!one.contains(first.to_string_lossy().as_ref()));
        let _ = std::fs::remove_dir_all(first);
        let _ = std::fs::remove_dir_all(second);
    }

    /// Manual check against the login Keychain. It writes and deletes one temporary item, so it
    /// stays ignored unless someone runs it on a Mac with an unlocked Keychain.
    #[test]
    #[ignore = "writes a temporary item to the user's login Keychain; run manually on macOS"]
    fn keychain_item_roundtrip_and_missing_entry() {
        use super::{MARKER_FILE, MAX_MARKER_BYTES, load_or_create_key, parse_marker};

        let dir = scratch("manual");
        super::super::secure::prepare_dir(&dir).expect("private scratch directory");
        let first = load_or_create_key(&dir).expect("create the identity");
        let second = load_or_create_key(&dir).expect("reload the identity");
        assert_eq!(first.to_bytes(), second.to_bytes());

        let raw = super::super::secure::read(&dir, MARKER_FILE, MAX_MARKER_BYTES)
            .expect("read the marker")
            .expect("marker exists");
        let marker = parse_marker(&raw).expect("valid marker");
        let account = account_for(&marker, &dir).expect("account");
        super::delete_item_for_test(&account).expect("delete the Keychain item");
        assert!(
            load_or_create_key(&dir).is_err(),
            "a missing Keychain item must never regenerate the identity"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
