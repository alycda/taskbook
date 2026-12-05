use std::io::{self, Write};

use base64::Engine;
use colored::Colorize;

use crate::api_client::{ApiClient, LoginRequest, RegisterRequest};
use crate::config::{Config, Remote, SupabaseConfig};
use crate::credentials::{Credentials, ServerSession, Session};
use crate::error::{Result, TaskbookError};
use crate::supabase::auth::{AuthClient, SignupOutcome};
use crate::supabase::session::{credentials_for, SessionManager};

fn prompt(message: &str) -> Result<String> {
    print!("{}", message);
    io::stdout()
        .flush()
        .map_err(|e| TaskbookError::General(format!("failed to flush stdout: {e}")))?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .map_err(|e| TaskbookError::General(format!("failed to read input: {e}")))?;
    Ok(input.trim().to_string())
}

fn prompt_password(message: &str) -> Result<String> {
    rpassword::prompt_password(message)
        .map_err(|e| TaskbookError::General(format!("failed to read password: {e}")))
}

/// Register a new account on the server (interactive).
pub fn register(
    server_url: Option<&str>,
    username: Option<&str>,
    email: Option<&str>,
    password: Option<&str>,
) -> Result<()> {
    println!("{}", "Register new account".bold());
    println!();

    let server = match server_url {
        Some(s) => s.to_string(),
        None => prompt("Server URL: ")?,
    };

    let user = match username {
        Some(u) => u.to_string(),
        None => prompt("Username: ")?,
    };

    let mail = match email {
        Some(e) => e.to_string(),
        None => prompt("Email: ")?,
    };

    let pass = match password {
        Some(p) => p.to_string(),
        None => {
            let p1 = prompt_password("Password: ")?;
            let p2 = prompt_password("Confirm password: ")?;
            if p1 != p2 {
                return Err(TaskbookError::Auth("passwords do not match".to_string()));
            }
            p1
        }
    };

    let client = ApiClient::new(&server, None);

    let resp = client.register(&RegisterRequest {
        username: user,
        email: mail,
        password: pass,
    })?;

    // Generate encryption key locally
    let key = taskbook_common::encryption::generate_key();
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(key);

    // Save credentials
    let creds = Credentials {
        server_url: server.clone(),
        encryption_key: key_b64.clone(),
        session: Session::Server(ServerSession { token: resp.token }),
    };
    creds.save()?;

    // Enable sync in config
    let mut config = Config::load_or_default();
    config.enable_sync(&server)?;

    println!();
    println!("{}", "Registration successful!".green().bold());
    println!("{}", "Sync is now enabled.".green());
    println!();
    println!(
        "{}",
        "Your encryption key (save this — it cannot be recovered):".yellow()
    );
    println!();
    println!("  {}", key_b64.bright_white().bold());
    println!();

    Ok(())
}

/// Log in to an existing account (interactive).
pub fn login(
    server_url: Option<&str>,
    username: Option<&str>,
    password: Option<&str>,
    encryption_key: Option<&str>,
) -> Result<()> {
    println!("{}", "Login".bold());
    println!();

    let server = match server_url {
        Some(s) => s.to_string(),
        None => prompt("Server URL: ")?,
    };

    let user = match username {
        Some(u) => u.to_string(),
        None => prompt("Username: ")?,
    };

    let pass = match password {
        Some(p) => p.to_string(),
        None => prompt_password("Password: ")?,
    };

    let key = match encryption_key {
        Some(k) => k.to_string(),
        None => prompt("Encryption key: ")?,
    };

    let client = ApiClient::new(&server, None);

    let resp = client.login(&LoginRequest {
        username: user,
        password: pass,
    })?;

    let creds = Credentials {
        server_url: server.clone(),
        encryption_key: key,
        session: Session::Server(ServerSession { token: resp.token }),
    };
    creds.save()?;

    // Enable sync in config
    let mut config = Config::load_or_default();
    config.enable_sync(&server)?;

    println!();
    println!("{}", "Login successful!".green().bold());
    println!("{}", "Sync is now enabled.".green());

    Ok(())
}

/// Log out and delete credentials.
pub fn logout() -> Result<()> {
    let config = Config::load_or_default();
    if let Some(creds) = Credentials::load()? {
        // Best-effort server-side session revocation
        match (&creds.session, &config.sync.remote) {
            (Session::Supabase(session), Remote::Supabase(sb)) => {
                // GoTrue rejects /logout for an expired access token, which
                // would leave the refresh token valid server-side. Go through
                // the session manager so a stale token is refreshed first.
                let token = SessionManager::from_credentials(sb)
                    .and_then(|m| m.access_token())
                    .unwrap_or_else(|_| session.token.clone());
                if let Err(e) = AuthClient::new(&sb.url, &sb.anon_key).logout(&token) {
                    eprintln!(
                        "{} could not revoke the session on the server ({e}); \
                         it stays valid there until it expires.",
                        "Warning:".yellow()
                    );
                }
            }
            // A Supabase session without its project config can't be revoked
            // (no anon key); deleting the file below is all we can do.
            (Session::Supabase(_), Remote::Server(_)) => {}
            (Session::Server(session), _) => {
                let _ = ApiClient::new(&creds.server_url, Some(&session.token)).logout();
            }
        }
    }

    Credentials::delete()?;

    // Disable sync in config
    let mut config = Config::load_or_default();
    config.disable_sync()?;

    println!("{}", "Logged out.".green());
    println!("{}", "Sync disabled, using local storage.".dimmed());

    Ok(())
}

/// Show current sync status.
pub fn status() -> Result<()> {
    let config = Config::load_or_default();
    match config.active_remote() {
        None => status_local(),
        Some(Remote::Server(server)) => status_server(&server.server_url),
        Some(Remote::Supabase(sb)) => status_supabase(sb),
    }
}

fn status_local() -> Result<()> {
    println!("Mode:   {}", "local".yellow().bold());
    match Credentials::load()? {
        Some(creds) => {
            println!("Credentials: {}", "saved".green());
            println!("Server URL:  {}", creds.server_url);
        }
        None => println!("Credentials: {}", "none".dimmed()),
    }
    Ok(())
}

fn status_server(server_url: &str) -> Result<()> {
    println!("Mode:   {}", "remote".green().bold());
    println!("Server: {}", server_url);
    let Some(creds) = Credentials::load()? else {
        println!("Credentials: {}", "none".dimmed());
        return Ok(());
    };
    println!("Credentials: {}", "saved".green());
    println!("Server URL:  {}", creds.server_url);
    let result = creds
        .server_token()
        .and_then(|token| ApiClient::new(&creds.server_url, Some(token)).get_me());
    match result {
        Ok(me) => {
            println!("Session:     {}", "valid".green());
            println!("Logged in as: {} ({})", me.username, me.email);
        }
        Err(e) => {
            println!("Session:     {}", "invalid".red());
            println!("Error:       {}", e);
        }
    }
    Ok(())
}

fn status_supabase(sb: &SupabaseConfig) -> Result<()> {
    println!("Mode:   {}", "supabase".green().bold());
    println!("Project: {}", sb.url);
    if Credentials::load()?.is_none() {
        println!("Credentials: {}", "none".dimmed());
        return Ok(());
    }
    println!("Credentials: {}", "saved".green());
    // Go through the session manager so an expired access token is
    // refreshed (and persisted) instead of reported as invalid.
    let result = crate::supabase::session::SessionManager::from_credentials(sb)
        .and_then(|s| s.access_token())
        .and_then(|t| AuthClient::new(&sb.url, &sb.anon_key).get_user(&t));
    match result {
        Ok(user) => {
            println!("Session:     {}", "valid".green());
            let username = user.user_metadata.get("username").and_then(|u| u.as_str());
            println!(
                "Logged in as: {}{}",
                user.email.as_deref().unwrap_or(&user.id),
                username.map(|u| format!(" ({u})")).unwrap_or_default()
            );
        }
        Err(e) => {
            println!("Session:     {}", "invalid".red());
            println!("Error:       {}", e);
        }
    }
    Ok(())
}

/// Resolve whether register/login targets Supabase, and with which project.
///
/// `--supabase-url` selects Supabase explicitly; `--server` selects tb-server.
/// With neither, a saved Supabase remote is reused (even if sync is disabled).
/// The anon key comes from `--anon-key`, then the config, then a prompt.
pub fn supabase_target(
    server: Option<&str>,
    supabase_url: Option<&str>,
    anon_key: Option<&str>,
) -> Option<SupabaseConfig> {
    let config = Config::load_or_default();
    let saved = match &config.sync.remote {
        Remote::Supabase(sb) => Some(sb),
        Remote::Server(_) => None,
    };
    let url = match (supabase_url, server, saved) {
        (Some(u), _, _) => u.to_string(),
        (None, Some(_), _) => return None,
        (None, None, Some(sb)) => sb.url.clone(),
        (None, None, None) => return None,
    };
    let anon_key = anon_key
        .map(str::to_string)
        .or_else(|| {
            saved
                .filter(|sb| sb.url == url)
                .map(|sb| sb.anon_key.clone())
        })
        .unwrap_or_default();
    Some(SupabaseConfig { url, anon_key })
}

fn require_anon_key(target: &mut SupabaseConfig) -> Result<()> {
    if target.anon_key.is_empty() {
        target.anon_key = prompt("Anon key: ")?;
    }
    Ok(())
}

/// Register a Supabase Auth user (email + password) and enable Supabase sync.
pub fn supabase_register(
    mut target: SupabaseConfig,
    username: Option<&str>,
    email: Option<&str>,
    password: Option<&str>,
) -> Result<()> {
    println!("{}", "Register new Supabase account".bold());
    println!();
    require_anon_key(&mut target)?;

    let mail = match email {
        Some(e) => e.to_string(),
        None => prompt("Email: ")?,
    };
    let pass = match password {
        Some(p) => p.to_string(),
        None => {
            let p1 = prompt_password("Password: ")?;
            let p2 = prompt_password("Confirm password: ")?;
            if p1 != p2 {
                return Err(TaskbookError::Auth("passwords do not match".to_string()));
            }
            p1
        }
    };

    let client = AuthClient::new(&target.url, &target.anon_key);
    let outcome = client.sign_up(&mail, &pass, username)?;

    // The key is generated locally either way and must be shown either way:
    // it never reaches Supabase and cannot be recovered.
    let key = taskbook_common::encryption::generate_key();
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(key);

    match outcome {
        SignupOutcome::Session(session) => {
            credentials_for(&target.url, &session, key_b64.clone()).save()?;
            let mut config = Config::load_or_default();
            config.enable_supabase_sync(target)?;
            println!();
            println!("{}", "Registration successful!".green().bold());
            println!("{}", "Supabase sync is now enabled.".green());
        }
        SignupOutcome::ConfirmationRequired { email } => {
            println!();
            println!(
                "{}",
                format!(
                    "Check {} for a confirmation link, then log in with --login and the key below.",
                    email.as_deref().unwrap_or("your inbox")
                )
                .yellow()
            );
        }
    }

    println!();
    println!(
        "{}",
        "Your encryption key (save this — it cannot be recovered):".yellow()
    );
    println!();
    println!("  {}", key_b64.bright_white().bold());
    println!();
    Ok(())
}

/// Sign in to Supabase Auth with email + password and enable Supabase sync.
pub fn supabase_login(
    mut target: SupabaseConfig,
    email: Option<&str>,
    password: Option<&str>,
    encryption_key: Option<&str>,
) -> Result<()> {
    println!("{}", "Login (Supabase)".bold());
    println!();
    require_anon_key(&mut target)?;

    let mail = match email {
        Some(e) => e.to_string(),
        None => prompt("Email: ")?,
    };
    let pass = match password {
        Some(p) => p.to_string(),
        None => prompt_password("Password: ")?,
    };
    let key = match encryption_key {
        Some(k) => k.to_string(),
        None => prompt("Encryption key: ")?,
    };

    let session =
        AuthClient::new(&target.url, &target.anon_key).sign_in_with_password(&mail, &pass)?;
    let creds = credentials_for(&target.url, &session, key);
    // Fail before saving anything if the key is malformed.
    creds.encryption_key_bytes()?;
    creds.save()?;

    let mut config = Config::load_or_default();
    config.enable_supabase_sync(target)?;

    println!();
    println!("{}", "Login successful!".green().bold());
    println!("{}", "Supabase sync is now enabled.".green());
    Ok(())
}
