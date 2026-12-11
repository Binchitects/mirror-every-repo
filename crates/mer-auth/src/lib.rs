//! Who may do what.
//!
//! - **Users** sign in to the web panel with a password and get a session.
//!   Roles: `viewer` (read), `operator` (approve, publish, roll back,
//!   maintenance), `admin` (users, tokens, repo settings).
//! - **Tokens** let package clients (apt, pip, CI) read private repos.
//!
//! Passwords are stored as Argon2id hashes. Session ids and token secrets are
//! random 256-bit values; only their SHA-256 is stored, so a copy of the
//! database does not let anyone sign in.
use argon2::password_hash::{Output, PasswordHash, PasswordHasher, SaltString};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use mer_core::Digest;
use mer_meta::{MetaError, TokenRow, UserRow};
use mer_storage::{now_ms, Storage};
use rand::RngCore;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const SESSION_TTL_MS: i64 = 12 * 3600 * 1000;
pub const MIN_PASSWORD_LEN: usize = 10;
pub const MAX_PASSWORD_LEN: usize = 1024;
/// Failed sign-ins of one name from one address before that pair waits.
const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(60);
/// Sign-in attempts per client address: this many at once, then one more
/// every `ATTEMPT_REFILL`. Each costs an Argon2 hash, so they are counted
/// before hashing; a successful one is given back.
const ATTEMPT_BURST: f64 = 10.0;
const ATTEMPT_REFILL: Duration = Duration::from_secs(6);
/// How long a sign-in waits for a free hasher before it is refused.
const HASH_WAIT: Duration = Duration::from_secs(3);
/// Entries kept in the per-address tables. When one is full, entries that
/// hold nothing back any more are dropped; when none is, a flood of
/// addresses clears it.
const MAX_TRACKED: usize = 10_000;
const TOKEN_PREFIX: &str = "mer_";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("wrong user name or password")]
    BadCredentials,
    #[error("too many failed attempts; try again in {0} seconds")]
    LockedOut(u64),
    #[error("too many sign-ins at once; try again in a moment")]
    Busy,
    #[error("{0}")]
    Invalid(String),
    #[error("not allowed: {0}")]
    Forbidden(String),
    #[error(transparent)]
    Meta(#[from] MetaError),
    #[error("password hashing failed: {0}")]
    Hash(String),
    #[error("the directory cannot be asked right now: {0}")]
    Directory(String),
}

/// Somewhere else that knows users and their passwords: a company
/// directory (LDAP, Active Directory).
pub trait Directory: Send + Sync {
    /// `Ok(Some(role))`: the password is right and the user may use the
    /// panel with that role. `Ok(None)`: wrong name or password, or a user
    /// who is in none of the groups that grant a role. `Err`: the directory
    /// could not be asked.
    fn check(&self, name: &str, password: &str) -> Result<Option<Role>, String>;
}

/// Stored where a local user has a password hash. It is not a valid hash,
/// so such a user can never sign in with a local password.
pub const DIRECTORY_USER: &str = "!directory";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }
    pub fn parse(s: &str) -> Result<Role, AuthError> {
        match s {
            "viewer" => Ok(Role::Viewer),
            "operator" => Ok(Role::Operator),
            "admin" => Ok(Role::Admin),
            other => Err(AuthError::Invalid(format!("unknown role {other:?} (viewer, operator or admin)"))),
        }
    }
}

/// A signed-in user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub role: Role,
    /// Must be echoed in a header on every state-changing request.
    pub csrf: String,
}

/// What `login` hands back. `token` goes into the session cookie.
#[derive(Clone, Debug)]
pub struct Login {
    pub token: String,
    pub identity: Identity,
}

/// A user name, and the client address a sign-in came from.
type NameAt = (String, Option<IpAddr>);
/// Consecutive failures, locked until, last failure.
type Failures = (u32, Option<Instant>, Instant);

pub struct Auth {
    st: Arc<Storage>,
    /// (user name, client address) -> (consecutive failures, locked until,
    /// last failure). Per address, so failures from elsewhere never lock a
    /// user out.
    failures: Mutex<HashMap<NameAt, Failures>>,
    /// Client address -> sign-in attempts left (fractional) and when counted.
    attempts: Mutex<HashMap<IpAddr, (f64, Instant)>>,
    hashers: Hashers,
    /// A real hash of a throwaway password, verified against when the user
    /// does not exist, so that case costs the same time as a wrong password.
    decoy_hash: String,
    directory: Mutex<Option<Arc<dyn Directory>>>,
    /// SHA-256 of the one-time token that lets the first administrator be
    /// created from the panel (`mer run` prints it). Kept in memory only.
    setup_token: Mutex<Option<Digest>>,
}

fn random_hex() -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

fn hash_password(password: &str) -> Result<String, AuthError> {
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let salt = SaltString::encode_b64(&salt).map_err(|e| AuthError::Hash(e.to_string()))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| AuthError::Hash(e.to_string()))?
        .to_string())
}

/// Check a password against a stored Argon2 hash, in `memory` (grown as
/// the hash's parameters need, and kept for the next check).
fn verify_password(password: &str, hash: &str, memory: &mut Vec<Block>) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else { return false };
    let (Some(salt), Some(expected)) = (parsed.salt, parsed.hash) else { return false };
    let (Ok(params), Ok(algorithm)) = (Params::try_from(&parsed), Algorithm::try_from(parsed.algorithm)) else { return false };
    let Ok(version) = parsed.version.map_or(Ok(Version::default()), Version::try_from) else { return false };
    let mut salt_buf = [0u8; 64];
    let Ok(salt) = salt.decode_b64(&mut salt_buf) else { return false };
    if memory.len() < params.block_count() {
        memory.resize(params.block_count(), Block::default());
    }
    let mut out = vec![0u8; expected.len()];
    if Argon2::new(algorithm, version, params).hash_password_into_with_memory(password.as_bytes(), salt, &mut out, &mut memory[..]).is_err() {
        return false;
    }
    // Output compares in constant time.
    Output::new(&out).is_ok_and(|o| o == expected)
}

/// A few password checks at a time, each in a memory buffer of its own
/// (19 MiB with the default parameters) that is kept and reused. However
/// many sign-ins arrive, hashing uses this much memory and no more.
struct Hashers {
    free: Mutex<Vec<Vec<Block>>>,
    freed: Condvar,
}

impl Hashers {
    fn new() -> Hashers {
        let n = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 4));
        Hashers { free: Mutex::new((0..n).map(|_| Vec::new()).collect()), freed: Condvar::new() }
    }

    /// Run `f` with a buffer, waiting a little for one. `None`: all busy.
    fn run<T>(&self, f: impl FnOnce(&mut Vec<Block>) -> T) -> Option<T> {
        let deadline = Instant::now() + HASH_WAIT;
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let mut memory = loop {
            if let Some(m) = free.pop() {
                break m;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            free = self.freed.wait_timeout(free, left).unwrap_or_else(|e| e.into_inner()).0;
        };
        drop(free);
        let result = f(&mut memory);
        self.free.lock().unwrap_or_else(|e| e.into_inner()).push(memory);
        self.freed.notify_one();
        Some(result)
    }
}

/// The address attempts are counted by: an IPv6 client usually has a whole
/// /64 to pick addresses from, so that counts as one.
fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
        },
        v4 => v4,
    }
}

/// At most `max` characters of a name, for the audit log.
fn shortened(name: &str, max: usize) -> String {
    match name.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &name[..i]),
        None => name.to_string(),
    }
}

fn check_name(kind: &str, name: &str) -> Result<(), AuthError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        && !name.starts_with(['.', '-']);
    if ok {
        Ok(())
    } else {
        Err(AuthError::Invalid(format!(
            "{kind} name {name:?}: use 1 to 64 lower-case letters, digits, '.', '_' or '-'"
        )))
    }
}

fn check_password(password: &str) -> Result<(), AuthError> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(AuthError::Invalid(format!("password must have at least {MIN_PASSWORD_LEN} characters")));
    }
    if password.len() > 1024 {
        return Err(AuthError::Invalid("password is too long".into()));
    }
    Ok(())
}

fn identity(user: &UserRow, csrf: String) -> Result<Identity, AuthError> {
    Ok(Identity { name: user.name.clone(), role: Role::parse(&user.role)?, csrf })
}

impl Auth {
    pub fn new(st: Arc<Storage>) -> Self {
        let decoy_hash = hash_password(&random_hex()).unwrap_or_default();
        Auth {
            st,
            failures: Mutex::default(),
            attempts: Mutex::default(),
            hashers: Hashers::new(),
            decoy_hash,
            directory: Mutex::new(None),
            setup_token: Mutex::new(None),
        }
    }

    /// Also accept users of a directory. Local users keep working and are
    /// checked first, so an administrator can still get in when the
    /// directory is down.
    pub fn set_directory(&self, directory: Arc<dyn Directory>) {
        *self.directory.lock().unwrap_or_else(|e| e.into_inner()) = Some(directory);
    }

    /// True until the first user exists. The first user must be an admin.
    pub fn needs_setup(&self) -> Result<bool, AuthError> {
        Ok(self.st.meta().read(|t| t.user_count())? == 0)
    }

    /// Make up a one-time setup token and return it: whoever has it may
    /// create the first administrator from the panel, while no user exists.
    pub fn new_setup_token(&self) -> String {
        let token = random_hex()[..32].to_string();
        *self.setup_token.lock().unwrap_or_else(|e| e.into_inner()) = Some(Digest::of(token.as_bytes()));
        token
    }

    /// Whether the panel may offer to create the first administrator.
    pub fn accepts_setup_token(&self) -> bool {
        self.setup_token.lock().unwrap_or_else(|e| e.into_inner()).is_some() && self.needs_setup().unwrap_or(false)
    }

    /// Create the first administrator with the setup token, and sign in.
    /// Attempts count against the client address like sign-ins, and are
    /// checked before any hashing; the token works once, and only while no
    /// user exists.
    pub fn setup_first_admin(&self, token: &str, name: &str, password: &str, client: Option<IpAddr>) -> Result<Login, AuthError> {
        if let Some(ip) = client.map(client_key) {
            self.take_attempt(ip).map_err(AuthError::LockedOut)?;
        }
        if !self.needs_setup()? {
            return Err(AuthError::Forbidden("an administrator exists already; sign in".into()));
        }
        // Both sides are hashes, so comparing them tells nothing about the token.
        let expected = *self.setup_token.lock().unwrap_or_else(|e| e.into_inner());
        if token.len() > 64 || expected.is_none() || expected != Some(Digest::of(token.trim().as_bytes())) {
            return Err(AuthError::Invalid("wrong setup token (it is printed in the server log)".into()));
        }
        check_name("user", name)?;
        check_password(password)?;
        let hash = hash_password(password)?;
        let user = self.st.meta().write(|t| {
            // Checked again here: two requests with the token may race.
            if t.user_count()? != 0 {
                return Err(MetaError::Conflict("an administrator exists already; sign in".into()));
            }
            t.user_create(name, &hash, Role::Admin.as_str(), now_ms())?;
            t.audit(now_ms(), name, "user.create", &format!("{name} (admin), the first user, with the setup token"))?;
            t.user_get(name)?.ok_or_else(|| MetaError::NotFound(name.to_string()))
        })?;
        *self.setup_token.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.open_session(&user)
    }

    // ---------------------------------------------------------------- users

    pub fn create_user(&self, name: &str, password: &str, role: Role, actor: &str) -> Result<(), AuthError> {
        check_name("user", name)?;
        check_password(password)?;
        let hash = hash_password(password)?;
        self.st.meta().write(|t| {
            if t.user_count()? == 0 && role != Role::Admin {
                return Err(MetaError::Invalid("the first user must be an admin".into()));
            }
            t.user_create(name, &hash, role.as_str(), now_ms())?;
            t.audit(now_ms(), actor, "user.create", &format!("{name} ({})", role.as_str()))?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn set_password(&self, name: &str, password: &str, actor: &str) -> Result<(), AuthError> {
        if self.st.meta().read(|t| t.user_get(name))?.is_some_and(|u| u.pw_hash == DIRECTORY_USER) {
            return Err(AuthError::Invalid(format!("{name} signs in through the directory; the password is changed there")));
        }
        check_password(password)?;
        let hash = hash_password(password)?;
        self.st.meta().write(|t| {
            t.user_set_password(name, &hash)?;
            t.audit(now_ms(), actor, "user.password", name)?;
            Ok(())
        })?;
        // A new password lifts every lockout of this name.
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).retain(|(n, _), _| n != name);
        Ok(())
    }

    /// Change role and/or disabled state. The last enabled admin is protected,
    /// so the panel can never lock everyone out.
    pub fn update_user(&self, name: &str, role: Option<Role>, disabled: Option<bool>, actor: &str) -> Result<(), AuthError> {
        self.st.meta().write(|t| {
            if let Some(role) = role {
                t.user_set_role(name, role.as_str())?;
            }
            if let Some(disabled) = disabled {
                t.user_set_disabled(name, disabled)?;
            }
            if t.admin_count()? == 0 {
                return Err(MetaError::Conflict("this would leave no enabled admin".into()));
            }
            let detail = format!(
                "{name}{}{}",
                role.map_or(String::new(), |r| format!(" role={}", r.as_str())),
                disabled.map_or(String::new(), |d| format!(" disabled={d}"))
            );
            t.audit(now_ms(), actor, "user.update", &detail)?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn users(&self) -> Result<Vec<UserRow>, AuthError> {
        Ok(self.st.meta().read(|t| t.user_list())?)
    }

    // ------------------------------------------------------------- sessions

    /// Check a password and open a session (no client address: the
    /// command line and tests).
    pub fn login(&self, name: &str, password: &str) -> Result<Login, AuthError> {
        self.login_from(name, password, None)
    }

    /// Take one sign-in attempt of a client address. `Err(seconds)` to wait.
    fn take_attempt(&self, client: IpAddr) -> Result<(), u64> {
        let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if attempts.len() >= MAX_TRACKED && !attempts.contains_key(&client) {
            // Addresses whose attempts have all come back are as good as new.
            attempts.retain(|_, (left, at)| *left + now.duration_since(*at).as_secs_f64() / ATTEMPT_REFILL.as_secs_f64() < ATTEMPT_BURST);
            if attempts.len() >= MAX_TRACKED {
                attempts.clear();
            }
        }
        let (left, at) = attempts.entry(client).or_insert((ATTEMPT_BURST, now));
        *left = (*left + now.duration_since(*at).as_secs_f64() / ATTEMPT_REFILL.as_secs_f64()).min(ATTEMPT_BURST);
        *at = now;
        if *left < 1.0 {
            return Err(((1.0 - *left) * ATTEMPT_REFILL.as_secs_f64()).ceil().max(1.0) as u64);
        }
        *left -= 1.0;
        Ok(())
    }

    /// Check a password and open a session. `client` is the address the
    /// attempt came from: attempts are limited per address before any
    /// hashing, and failures lock out that name from that address only.
    pub fn login_from(&self, name: &str, password: &str, client: Option<IpAddr>) -> Result<Login, AuthError> {
        let client = client.map(client_key);
        if let Some(ip) = client {
            self.take_attempt(ip).map_err(AuthError::LockedOut)?;
        }
        // No real name or password is this long: refuse without hashing, and
        // keep the audit line short.
        if name.len() > 64 || password.len() > MAX_PASSWORD_LEN {
            let _ = self.st.meta().write(|t| t.audit(now_ms(), &shortened(name, 64), "login.failed", "name or password too long"));
            return Err(AuthError::BadCredentials);
        }
        let key = (name.to_string(), client);
        {
            let failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, Some(until), _)) = failures.get(&key) {
                let now = Instant::now();
                if *until > now {
                    return Err(AuthError::LockedOut((*until - now).as_secs().max(1)));
                }
            }
        }
        let mut user = self.st.meta().read(|t| t.user_get(name))?;
        let directory = self.directory.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let local = user.as_ref().is_some_and(|u| u.pw_hash != DIRECTORY_USER);
        let good = match (&directory, local) {
            // Not a local user, and there is a directory to ask.
            (Some(directory), false) if check_name("user", name).is_ok() && !user.as_ref().is_some_and(|u| u.disabled) => {
                match directory.check(name, password) {
                    Ok(Some(role)) => {
                        // Remember the user (for sessions and the audit log) with the role the directory gives now.
                        let known = user.is_some();
                        user = Some(self.st.meta().write(|t| {
                            if !known {
                                t.user_create(name, DIRECTORY_USER, role.as_str(), now_ms())?;
                                t.audit(now_ms(), name, "user.from_directory", role.as_str())?;
                            } else {
                                t.user_set_role(name, role.as_str())?;
                            }
                            t.user_get(name)?.ok_or_else(|| MetaError::NotFound(name.to_string()))
                        })?);
                        true
                    }
                    Ok(None) => false,
                    Err(e) => {
                        let _ = self.st.meta().write(|t| t.audit(now_ms(), name, "login.directory_error", &e));
                        return Err(AuthError::Directory(e));
                    }
                }
            }
            // Hash even when the user does not exist, so the answer takes the same
            // time and does not reveal which names are real.
            _ => {
                let hash = user.as_ref().map_or(self.decoy_hash.as_str(), |u| u.pw_hash.as_str());
                let right = self.hashers.run(|memory| verify_password(password, hash, memory)).ok_or(AuthError::Busy)?;
                right && user.as_ref().is_some_and(|u| !u.disabled)
            }
        };
        let Some(user) = user.filter(|_| good) else {
            let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if failures.len() >= MAX_TRACKED && !failures.contains_key(&key) {
                // Lockouts that ended, and failures a lockout long ago, first.
                failures.retain(|_, (_, until, last)| until.is_some_and(|u| u > now) || now.duration_since(*last) < LOCKOUT);
                if failures.len() >= MAX_TRACKED {
                    failures.clear(); // bound memory under a flood of made-up names
                }
            }
            let entry = failures.entry(key).or_insert((0, None, now));
            entry.0 += 1;
            entry.2 = now;
            if entry.0 >= MAX_FAILURES {
                *entry = (0, Some(now + LOCKOUT), now);
            }
            let _ = self.st.meta().write(|t| t.audit(now_ms(), name, "login.failed", ""));
            return Err(AuthError::BadCredentials);
        };
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        // A sign-in that worked does not count against its address.
        if let Some(ip) = client {
            if let Some((left, _)) = self.attempts.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&ip) {
                *left = (*left + 1.0).min(ATTEMPT_BURST);
            }
        }

        self.open_session(&user)
    }

    fn open_session(&self, user: &UserRow) -> Result<Login, AuthError> {
        let token = random_hex();
        let csrf = random_hex();
        let now = now_ms();
        self.st.meta().write(|t| {
            t.session_create(&Digest::of(token.as_bytes()), user.id, &csrf, now, now + SESSION_TTL_MS)?;
            t.audit(now, &user.name, "login", "")?;
            Ok(())
        })?;
        Ok(Login { token, identity: identity(user, csrf)? })
    }

    /// The user behind a session cookie, if the session is still valid.
    pub fn session(&self, token: &str) -> Option<Identity> {
        if token.len() != 64 {
            return None;
        }
        let row = self.st.meta().read(|t| t.session_get(&Digest::of(token.as_bytes()), now_ms())).ok()??;
        identity(&row.user, row.csrf).ok()
    }

    pub fn logout(&self, token: &str) {
        let _ = self.st.meta().write(|t| t.session_delete(&Digest::of(token.as_bytes())));
    }

    // --------------------------------------------------------------- tokens

    /// Create a read token for package clients. The secret is returned once
    /// and cannot be recovered later.
    pub fn create_token(&self, name: &str, repo: Option<&str>, actor: &str) -> Result<String, AuthError> {
        check_name("token", name)?;
        let secret = format!("{TOKEN_PREFIX}{}", random_hex());
        self.st.meta().write(|t| {
            if let Some(repo) = repo {
                t.repo_require(repo)?;
            }
            t.token_create(name, &Digest::of(secret.as_bytes()), repo, actor, now_ms())?;
            t.audit(now_ms(), actor, "token.create", &format!("{name} repo={}", repo.unwrap_or("*")))?;
            Ok(())
        })?;
        Ok(secret)
    }

    pub fn revoke_token(&self, name: &str, actor: &str) -> Result<(), AuthError> {
        self.st.meta().write(|t| {
            t.token_revoke(name)?;
            t.audit(now_ms(), actor, "token.revoke", name)?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn tokens(&self) -> Result<Vec<TokenRow>, AuthError> {
        Ok(self.st.meta().read(|t| t.token_list())?)
    }

    /// May the bearer of `secret` read `repo`? Returns the token name.
    pub fn check_token(&self, secret: &str, repo: &str) -> Option<String> {
        if !secret.starts_with(TOKEN_PREFIX) || secret.len() != TOKEN_PREFIX.len() + 64 {
            return None;
        }
        let token = self.st.meta().read(|t| t.token_find(&Digest::of(secret.as_bytes()))).ok()??;
        if token.repo.as_deref().is_some_and(|r| r != repo) {
            return None;
        }
        // "Last used" is for the panel; one write per minute per token is enough.
        let now = now_ms();
        if token.last_used_at.is_none_or(|t| now - t > 60_000) {
            let _ = self.st.meta().write(|t| t.token_touch(token.id, now));
        }
        Some(token.name)
    }
}

/// Does `have` meet `need`? Used by every protected action.
pub fn require(have: Role, need: Role) -> Result<(), AuthError> {
    if have >= need {
        Ok(())
    } else {
        Err(AuthError::Forbidden(format!("needs the {} role", need.as_str())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> (tempfile::TempDir, Arc<Storage>, Auth) {
        let dir = tempfile::tempdir().unwrap();
        let st = Arc::new(Storage::open(dir.path()).unwrap());
        let auth = Auth::new(st.clone());
        (dir, st, auth)
    }

    const PW: &str = "correct horse battery";

    #[test]
    fn the_setup_token_creates_one_admin_once() {
        let (_d, _st, a) = auth();
        let ip: Option<IpAddr> = Some("192.0.2.7".parse().unwrap());
        assert!(!a.accepts_setup_token(), "no token until one is made");
        assert!(a.setup_first_admin("x", "admin", PW, ip).is_err());
        let token = a.new_setup_token();
        assert!(a.accepts_setup_token());
        assert!(matches!(a.setup_first_admin("wrong", "admin", PW, ip), Err(AuthError::Invalid(_))));
        assert!(matches!(a.setup_first_admin(&token, "admin", "short", ip), Err(AuthError::Invalid(_))));
        let login = a.setup_first_admin(&token, "admin", PW, ip).unwrap();
        assert_eq!(login.identity.role, Role::Admin);
        assert!(a.session(&login.token).is_some(), "signed in");
        assert!(!a.accepts_setup_token());
        // Used up, and no second administrator through it either way.
        assert!(matches!(a.setup_first_admin(&token, "other", PW, ip), Err(AuthError::Forbidden(_))));
        let again = a.new_setup_token();
        assert!(matches!(a.setup_first_admin(&again, "other", PW, ip), Err(AuthError::Forbidden(_))));
        assert_eq!(a.users().unwrap().len(), 1);
        // Guesses are limited per address like sign-ins.
        let (_d, _st, b) = auth();
        b.new_setup_token();
        let refused = (0..20).filter(|_| matches!(b.setup_first_admin("guess", "admin", PW, ip), Err(AuthError::LockedOut(_)))).count();
        assert!(refused >= 9, "{refused}");
    }

    #[test]
    fn first_user_must_be_admin_and_names_and_passwords_are_checked() {
        let (_d, _st, a) = auth();
        assert!(a.needs_setup().unwrap());
        assert!(a.create_user("bob", PW, Role::Viewer, "cli").is_err(), "first user must be admin");
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        assert!(!a.needs_setup().unwrap());
        a.create_user("bob", PW, Role::Viewer, "alice").unwrap();
        assert!(matches!(a.create_user("bob", PW, Role::Viewer, "alice"), Err(AuthError::Meta(MetaError::Conflict(_)))));
        for bad in ["", "Alice", "a b", "../x", "-x", &"x".repeat(65)] {
            assert!(matches!(a.create_user(bad, PW, Role::Viewer, "alice"), Err(AuthError::Invalid(_))), "{bad:?}");
        }
        assert!(matches!(a.create_user("carol", "short", Role::Viewer, "alice"), Err(AuthError::Invalid(_))));
    }

    #[test]
    fn login_gives_a_session_and_wrong_credentials_do_not() {
        let (_d, st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        let login = a.login("alice", PW).unwrap();
        assert_eq!(login.token.len(), 64);
        assert_eq!(a.session(&login.token).unwrap(), login.identity);
        assert_eq!(login.identity.role, Role::Admin);

        assert!(matches!(a.login("alice", "wrong password!"), Err(AuthError::BadCredentials)));
        assert!(matches!(a.login("nobody", PW), Err(AuthError::BadCredentials)), "same error for unknown users");
        assert!(a.session("").is_none());
        assert!(a.session(&"0".repeat(64)).is_none());
        assert!(a.session(&login.token[..63]).is_none());

        // Neither the password nor the session id is stored in the database.
        let user = st.meta().read(|t| t.user_get("alice")).unwrap().unwrap();
        assert!(user.pw_hash.starts_with("$argon2id$") && !user.pw_hash.contains(PW));
        let raw = std::fs::read(st.root().join("meta.db")).unwrap();
        let wal = std::fs::read(st.root().join("meta.db-wal")).unwrap_or_default();
        for haystack in [&raw, &wal] {
            assert!(!haystack.windows(login.token.len()).any(|w| w == login.token.as_bytes()), "session id on disk");
        }

        a.logout(&login.token);
        assert!(a.session(&login.token).is_none());
    }

    #[test]
    fn two_users_get_different_hashes_for_the_same_password() {
        let (_d, st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        a.create_user("bob", PW, Role::Viewer, "cli").unwrap();
        let hash = |n: &str| st.meta().read(|t| t.user_get(n)).unwrap().unwrap().pw_hash;
        assert_ne!(hash("alice"), hash("bob"), "per-user salt");
    }

    #[test]
    fn repeated_failures_lock_the_account_for_a_while() {
        let (_d, _st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        for _ in 0..MAX_FAILURES {
            assert!(matches!(a.login("alice", "guess guess guess"), Err(AuthError::BadCredentials)));
        }
        // Even the right password is refused during the lockout.
        assert!(matches!(a.login("alice", PW), Err(AuthError::LockedOut(_))));
        // An admin resetting the password lifts it.
        a.set_password("alice", "a brand new password", "cli").unwrap();
        assert!(a.login("alice", "a brand new password").is_ok());
    }

    #[test]
    fn failures_lock_out_one_name_from_one_address_only() {
        let (_d, _st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        let (attacker, alice) = (Some("192.0.2.66".parse().unwrap()), Some("192.0.2.7".parse().unwrap()));
        for _ in 0..MAX_FAILURES {
            assert!(matches!(a.login_from("alice", "guess guess guess", attacker), Err(AuthError::BadCredentials)));
        }
        assert!(matches!(a.login_from("alice", PW, attacker), Err(AuthError::LockedOut(_))));
        assert!(a.login_from("alice", PW, alice).is_ok(), "someone else's failures do not lock alice out");
    }

    /// Full tables drop what holds nothing back, not every lockout.
    #[test]
    fn full_tables_keep_the_lockouts_that_still_hold() {
        let (_d, _st, a) = auth();
        let now = Instant::now();
        let long_ago = now - Duration::from_secs(600);
        let locked: IpAddr = "192.0.2.66".parse().unwrap();
        while a.take_attempt(locked).is_ok() {}
        {
            let mut attempts = a.attempts.lock().unwrap();
            for i in 0..MAX_TRACKED as u32 - 1 {
                attempts.insert(IpAddr::V4((0x0a00_0000 + i).into()), (ATTEMPT_BURST - 1.0, long_ago));
            }
        }
        assert!(a.take_attempt("192.0.2.1".parse().unwrap()).is_ok());
        assert!(a.take_attempt(locked).is_err(), "still waiting");
        assert!(a.attempts.lock().unwrap().len() < 10);
        // Every entry still counting: cleared, so memory stays bounded.
        {
            let mut attempts = a.attempts.lock().unwrap();
            for i in 0..MAX_TRACKED as u32 {
                attempts.insert(IpAddr::V4((0x0b00_0000 + i).into()), (0.0, now));
            }
        }
        assert!(a.take_attempt("192.0.2.2".parse().unwrap()).is_ok());
        assert_eq!(a.attempts.lock().unwrap().len(), 1);

        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        let attacker = Some("192.0.2.77".parse().unwrap());
        for _ in 0..MAX_FAILURES {
            assert!(matches!(a.login_from("alice", "guess guess guess", attacker), Err(AuthError::BadCredentials)));
        }
        {
            let mut failures = a.failures.lock().unwrap();
            for i in 0..MAX_TRACKED {
                failures.insert((format!("made-up-{i}"), attacker), (1, None, long_ago));
            }
        }
        assert!(matches!(a.login_from("bob", "guess guess guess", attacker), Err(AuthError::BadCredentials)));
        assert!(matches!(a.login_from("alice", PW, attacker), Err(AuthError::LockedOut(_))), "the lockout held");
        assert!(a.failures.lock().unwrap().len() < 10);
    }

    #[test]
    fn attempts_are_limited_per_address_before_any_hashing() {
        let (_d, st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        let flood: IpAddr = "2001:db8:1:2::66".parse().unwrap();
        assert!(matches!(a.login_from("u0", "guess guess guess", Some(flood)), Err(AuthError::BadCredentials)));
        // Use up the rest at once (hashing each would take longer than a refill).
        while a.take_attempt(client_key(flood)).is_ok() {}
        // The same /64, another name, even the right password: wait first.
        let same_net = Some("2001:db8:1:2::99".parse().unwrap());
        assert!(matches!(a.login_from("alice", PW, same_net), Err(AuthError::LockedOut(_))));
        // Other addresses are not affected, and a success is given back.
        let elsewhere = Some("2001:db8:9::1".parse().unwrap());
        for _ in 0..(ATTEMPT_BURST as usize + 5) {
            assert!(a.login_from("alice", PW, elsewhere).is_ok());
        }
        // A huge name is refused unhashed, and the audit line stays short.
        let huge = "x".repeat(100_000);
        assert!(matches!(a.login_from(&huge, PW, elsewhere), Err(AuthError::BadCredentials)));
        let last = st.meta().read(|t| t.audit_list(1)).unwrap().remove(0);
        assert!(last.actor.len() < 100 && last.action == "login.failed", "{}", last.actor);
    }

    #[test]
    fn hashing_waits_for_a_free_buffer_then_gives_up() {
        let busy = Hashers { free: Mutex::new(Vec::new()), freed: Condvar::new() };
        let t = Instant::now();
        assert!(busy.run(|_| ()).is_none());
        assert!(t.elapsed() >= HASH_WAIT);
        let one = Hashers { free: Mutex::new(vec![Vec::new()]), freed: Condvar::new() };
        let hash = hash_password(PW).unwrap();
        assert_eq!(one.run(|m| verify_password(PW, &hash, m)), Some(true));
        assert_eq!(one.run(|m| verify_password("wrong password", &hash, m)), Some(false));
        assert!(one.free.lock().unwrap()[0].len() >= 19 * 1024, "the buffer is kept for the next check");
    }

    #[test]
    fn password_change_and_disable_end_sessions() {
        let (_d, _st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        a.create_user("bob", PW, Role::Operator, "cli").unwrap();
        let s1 = a.login("bob", PW).unwrap().token;
        a.set_password("bob", "another long password", "alice").unwrap();
        assert!(a.session(&s1).is_none());
        assert!(a.login("bob", PW).is_err());
        let s2 = a.login("bob", "another long password").unwrap().token;
        a.update_user("bob", None, Some(true), "alice").unwrap();
        assert!(a.session(&s2).is_none());
        assert!(matches!(a.login("bob", "another long password"), Err(AuthError::BadCredentials)), "disabled user");
    }

    #[test]
    fn the_last_admin_cannot_be_demoted_or_disabled() {
        let (_d, _st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        a.create_user("bob", PW, Role::Viewer, "cli").unwrap();
        assert!(a.update_user("alice", Some(Role::Viewer), None, "alice").is_err());
        assert!(a.update_user("alice", None, Some(true), "alice").is_err());
        assert_eq!(a.login("alice", PW).unwrap().identity.role, Role::Admin, "nothing changed");
        // With a second admin it is allowed.
        a.update_user("bob", Some(Role::Admin), None, "alice").unwrap();
        a.update_user("alice", Some(Role::Viewer), None, "bob").unwrap();
        assert_eq!(a.login("alice", PW).unwrap().identity.role, Role::Viewer);
    }

    #[test]
    fn role_order() {
        assert!(require(Role::Admin, Role::Operator).is_ok());
        assert!(require(Role::Operator, Role::Operator).is_ok());
        assert!(matches!(require(Role::Viewer, Role::Operator), Err(AuthError::Forbidden(_))));
        assert!(matches!(require(Role::Operator, Role::Admin), Err(AuthError::Forbidden(_))));
        assert!(Role::parse("root").is_err());
    }

    #[test]
    fn tokens_grant_read_access_to_their_repo_only() {
        let (_d, st, a) = auth();
        st.create_repo("debian", "apt").unwrap();
        st.create_repo("internal", "raw").unwrap();
        let scoped = a.create_token("ci-debian", Some("debian"), "alice").unwrap();
        let global = a.create_token("ops", None, "alice").unwrap();
        assert!(scoped.starts_with("mer_") && scoped.len() == 68);
        assert_ne!(scoped, global);

        assert_eq!(a.check_token(&scoped, "debian").as_deref(), Some("ci-debian"));
        assert_eq!(a.check_token(&scoped, "internal"), None);
        assert_eq!(a.check_token(&global, "internal").as_deref(), Some("ops"));
        assert_eq!(a.check_token("mer_guess", "debian"), None);
        assert_eq!(a.check_token(&scoped.replace("mer_", "xxx_"), "debian"), None);
        assert_eq!(a.check_token("", "debian"), None);

        assert!(a.create_token("x", Some("no-such-repo"), "alice").is_err());
        assert!(a.create_token("ci-debian", None, "alice").is_err(), "names are unique");

        a.revoke_token("ci-debian", "alice").unwrap();
        assert_eq!(a.check_token(&scoped, "debian"), None);
        let listed = a.tokens().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().find(|t| t.name == "ops").unwrap().last_used_at.is_some());
    }

    #[test]
    fn access_changes_are_audited() {
        let (_d, st, a) = auth();
        a.create_user("alice", PW, Role::Admin, "cli").unwrap();
        let _ = a.login("alice", "wrong wrong wrong");
        a.login("alice", PW).unwrap();
        a.create_token("ops", None, "alice").unwrap();
        let actions: Vec<String> =
            st.meta().read(|t| t.audit_list(10)).unwrap().into_iter().rev().map(|r| r.action).collect();
        assert_eq!(actions, ["user.create", "login.failed", "login", "token.create"]);
        assert_eq!(st.meta().read(|t| t.audit_verify()).unwrap(), Ok(4));
    }
}

#[cfg(test)]
mod directory_tests {
    use super::*;

    const PW: &str = "a long enough password";

    /// A directory with fixed users: name -> (password, role or none).
    struct Fake {
        users: Vec<(&'static str, &'static str, Option<Role>)>,
        down: Mutex<bool>,
        asked: Mutex<Vec<String>>,
    }

    impl Directory for Fake {
        fn check(&self, name: &str, password: &str) -> Result<Option<Role>, String> {
            self.asked.lock().unwrap().push(name.to_string());
            if *self.down.lock().unwrap() {
                return Err("connection refused".into());
            }
            Ok(self.users.iter().find(|(n, p, _)| *n == name && *p == password).and_then(|(_, _, role)| *role))
        }
    }

    fn rig() -> (tempfile::TempDir, Auth, Arc<Fake>) {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::new(Arc::new(Storage::open(dir.path()).unwrap()));
        auth.create_user("root", PW, Role::Admin, "cli").unwrap();
        let fake = Arc::new(Fake { users: vec![("dana", "dir-password-1", Some(Role::Operator)), ("norole", "dir-password-2", None)], down: Mutex::new(false), asked: Mutex::default() });
        auth.set_directory(fake.clone());
        (dir, auth, fake)
    }

    #[test]
    fn directory_users_sign_in_with_the_role_the_directory_gives() {
        let (_d, auth, fake) = rig();
        let login = auth.login("dana", "dir-password-1").unwrap();
        assert_eq!((login.identity.name.as_str(), login.identity.role), ("dana", Role::Operator));
        assert_eq!(auth.session(&login.token).unwrap().role, Role::Operator);
        let listed = auth.users().unwrap();
        assert_eq!(listed.iter().find(|u| u.name == "dana").unwrap().pw_hash, DIRECTORY_USER);

        assert!(matches!(auth.login("dana", "wrong"), Err(AuthError::BadCredentials)));
        assert!(matches!(auth.login("norole", "dir-password-2"), Err(AuthError::BadCredentials)), "right password, but in no group that grants a role");
        assert!(matches!(auth.login("nobody", "x"), Err(AuthError::BadCredentials)));
        assert!(!auth.users().unwrap().iter().any(|u| u.name == "norole" || u.name == "nobody"), "only users who got in are remembered");
        // A directory user has no local password: not to sign in with, not to set.
        assert!(matches!(auth.login("dana", DIRECTORY_USER), Err(AuthError::BadCredentials)));
        assert!(matches!(auth.set_password("dana", PW, "root"), Err(AuthError::Invalid(_))));
        // Names that could not be local users are not sent to the directory at all.
        assert!(matches!(auth.login("dana)(uid=*", "x"), Err(AuthError::BadCredentials)));
        assert!(!fake.asked.lock().unwrap().iter().any(|n| n.contains('(')));
    }

    #[test]
    fn local_users_come_first_and_work_when_the_directory_is_down() {
        let (_d, auth, fake) = rig();
        assert_eq!(auth.login("root", PW).unwrap().identity.role, Role::Admin);
        assert!(matches!(auth.login("root", "wrong"), Err(AuthError::BadCredentials)));
        assert!(fake.asked.lock().unwrap().is_empty(), "a local user's password never goes to the directory");

        *fake.down.lock().unwrap() = true;
        assert_eq!(auth.login("root", PW).unwrap().identity.role, Role::Admin);
        assert!(matches!(auth.login("dana", "dir-password-1"), Err(AuthError::Directory(_))));
    }

    #[test]
    fn role_changes_disabling_and_lockout_apply_to_directory_users() {
        let (_d, auth, _fake) = rig();
        auth.login("dana", "dir-password-1").unwrap();
        // The role is what the directory says at each sign-in, not what was stored.
        auth.update_user("dana", Some(Role::Viewer), None, "root").unwrap();
        assert_eq!(auth.login("dana", "dir-password-1").unwrap().identity.role, Role::Operator);
        // An administrator here can still shut a directory user out.
        auth.update_user("dana", None, Some(true), "root").unwrap();
        assert!(matches!(auth.login("dana", "dir-password-1"), Err(AuthError::BadCredentials)));
        auth.update_user("dana", None, Some(false), "root").unwrap();
        for _ in 0..MAX_FAILURES {
            let _ = auth.login("dana", "wrong");
        }
        assert!(matches!(auth.login("dana", "dir-password-1"), Err(AuthError::LockedOut(_))));
    }
}
