// User Management - User profiles, password hashing, and chat persistence

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use argon2::Argon2;
use bcrypt::{hash, verify, DEFAULT_COST};
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use chrono::Utc;
use tauri::{AppHandle, Manager, State};
use uuid::Uuid;

const PROFILE_LOCKED: &str = "This profile is locked. Enter its password first.";
const NONCE_LEN: usize = 24;

/// The profile whose password was entered in this run, and the key to its chat history.
/// Held only in memory, so every profile is locked again when the app restarts.
#[derive(Default)]
pub struct Session(Mutex<Option<UnlockedProfile>>);

struct UnlockedProfile {
    user_id: String,
    chat_key: [u8; 32],
}

impl Session {
    fn unlock(&self, user_id: &str, chat_key: [u8; 32]) {
        *self.0.lock().unwrap() = Some(UnlockedProfile { user_id: user_id.to_string(), chat_key });
    }

    fn lock(&self) {
        *self.0.lock().unwrap() = None;
    }

    fn user_id(&self) -> Option<String> {
        self.0.lock().unwrap().as_ref().map(|p| p.user_id.clone())
    }

    /// The chat key, if `user_id` is the unlocked profile.
    fn chat_key(&self, user_id: &str) -> Result<[u8; 32], String> {
        match self.0.lock().unwrap().as_ref() {
            Some(p) if p.user_id == user_id => Ok(p.chat_key),
            _ => Err(PROFILE_LOCKED.to_string()),
        }
    }
}

fn derive_chat_key(password: &str, salt: &str) -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt.as_bytes(), &mut key)
        .map_err(|e| format!("Failed to derive chat key: {}", e))?;
    Ok(key)
}

/// Encrypts messages as nonce || ciphertext. The user id is bound in as associated data,
/// so one profile's file cannot be swapped into another's folder.
fn encrypt_chat(key: &[u8; 32], user_id: &str, messages: &[ChatMessage]) -> Result<Vec<u8>, String> {
    let plaintext = serde_json::to_vec(messages)
        .map_err(|e| format!("Failed to serialize chat history: {}", e))?;
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let ciphertext = XChaCha20Poly1305::new(key.into())
        .encrypt(&nonce, Payload { msg: &plaintext, aad: user_id.as_bytes() })
        .map_err(|_| "Failed to encrypt chat history".to_string())?;
    Ok([nonce.as_slice(), &ciphertext].concat())
}

fn decrypt_chat(key: &[u8; 32], user_id: &str, data: &[u8]) -> Result<Vec<ChatMessage>, String> {
    if data.len() < NONCE_LEN {
        return Err("Chat history file is corrupt".to_string());
    }
    let (nonce, ciphertext) = data.split_at(NONCE_LEN);
    let plaintext = XChaCha20Poly1305::new(key.into())
        .decrypt(XNonce::from_slice(nonce), Payload { msg: ciphertext, aad: user_id.as_bytes() })
        .map_err(|_| "Chat history could not be decrypted".to_string())?;
    serde_json::from_slice(&plaintext).map_err(|e| format!("Failed to parse chat history: {}", e))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct User {
    pub id: String,
    pub name: String,
    #[serde(default)]
    password_hash: String, // Defaults to empty string if missing (for backward compatibility)
    /// Salt for the chat encryption key. Profiles created before encryption get one on next unlock.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    chat_key_salt: String,
    #[serde(default = "default_language")]
    pub language: String, // Language code (e.g., "en", "es", "fr")
    pub created_at: String,
}

fn default_language() -> String {
    "en".to_string()
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct UserPublic {
    pub id: String,
    pub name: String,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatMessage {
    pub role: String, // "user" | "assistant"
    pub content: String,
    pub timestamp: String,
}

/// Get app data directory. Uses Tauri's writable app data dir (e.g. ~/Library/Application Support/com.confidant)
/// so the packaged app can write when run from DMG; falls back to project-relative path for dev.
fn get_app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let base_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    let data_dir = base_dir.join("data");
    fs::create_dir_all(&data_dir)
        .map_err(|e| format!("Failed to create data directory: {}", e))?;
    Ok(data_dir)
}

/// Get users file path
fn get_users_file_path(app: &AppHandle) -> Result<PathBuf, String> {
    let data_dir = get_app_data_dir(app)?;
    Ok(data_dir.join("users.json"))
}

/// Get user directory path
fn get_user_dir_path(app: &AppHandle, user_id: &str) -> Result<PathBuf, String> {
    let data_dir = get_app_data_dir(app)?;
    let users_dir = data_dir.join("users");
    fs::create_dir_all(&users_dir)
        .map_err(|e| format!("Failed to create users directory: {}", e))?;
    Ok(users_dir.join(user_id))
}

/// Path to the user's encrypted chat file.
fn get_chat_history_path(app: &AppHandle, user_id: &str) -> Result<PathBuf, String> {
    let user_dir = get_user_dir_path(app, user_id)?;
    Ok(user_dir.join("chats.enc"))
}

/// Path to the plaintext chat file written by older versions; it is encrypted and removed on first load.
fn get_legacy_chat_history_path(app: &AppHandle, user_id: &str) -> Result<PathBuf, String> {
    let user_dir = get_user_dir_path(app, user_id)?;
    Ok(user_dir.join("chats.json"))
}

fn write_chat_file(app: &AppHandle, key: &[u8; 32], user_id: &str, messages: &[ChatMessage]) -> Result<(), String> {
    let chat_file = get_chat_history_path(app, user_id)?;
    if let Some(parent) = chat_file.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create user directory: {}", e))?;
    }
    fs::write(&chat_file, encrypt_chat(key, user_id, messages)?)
        .map_err(|e| format!("Failed to write chat history: {}", e))?;
    let legacy = get_legacy_chat_history_path(app, user_id)?;
    if legacy.exists() {
        fs::remove_file(&legacy)
            .map_err(|e| format!("Failed to remove plaintext chat history: {}", e))?;
    }
    Ok(())
}

/// One-time reverse migration: if user has multi-chat format (chat_list.json + chats/*.json),
/// take the most recent chat's messages, write to chats.json, then remove the new format.
#[derive(Debug, Deserialize)]
struct ChatSummaryLegacy {
    id: String,
    updated_at: String,
}

#[derive(Debug, Deserialize)]
struct ChatListLegacy {
    chats: Vec<ChatSummaryLegacy>,
}

fn migrate_multi_chat_to_single_if_needed(app: &AppHandle, user_id: &str) -> Result<(), String> {
    let user_dir = get_user_dir_path(app, user_id)?;
    let list_path = user_dir.join("chat_list.json");
    if !list_path.exists() {
        return Ok(());
    }
    let content = fs::read_to_string(&list_path)
        .map_err(|e| format!("Failed to read chat list: {}", e))?;
    let list: ChatListLegacy = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse chat list: {}", e))?;
    let mut chats = list.chats;
    chats.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let latest_id = chats.first().map(|c| c.id.as_str()).ok_or("Empty chat list")?;
    let msg_path = user_dir.join("chats").join(format!("{}.json", latest_id));
    if !msg_path.exists() {
        fs::remove_file(&list_path).ok();
        return Ok(());
    }
    let msg_content = fs::read_to_string(&msg_path)
        .map_err(|e| format!("Failed to read chat messages: {}", e))?;
    let messages: Vec<ChatMessage> = serde_json::from_str(&msg_content)
        .map_err(|e| format!("Failed to parse chat messages: {}", e))?;
    let chat_file = get_legacy_chat_history_path(app, user_id)?;
    if let Some(p) = chat_file.parent() {
        fs::create_dir_all(p).map_err(|e| format!("Failed to create user dir: {}", e))?;
    }
    let out = serde_json::to_string_pretty(&messages)
        .map_err(|e| format!("Failed to serialize messages: {}", e))?;
    fs::write(&chat_file, out)
        .map_err(|e| format!("Failed to write chats.json: {}", e))?;
    fs::remove_file(&list_path)
        .map_err(|e| format!("Failed to remove chat list: {}", e))?;
    let chats_dir = user_dir.join("chats");
    if chats_dir.exists() {
        if let Ok(entries) = fs::read_dir(&chats_dir) {
            for e in entries.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
        let _ = fs::remove_dir(&chats_dir);
    }
    Ok(())
}

/// Load users from file
fn load_users(app: &AppHandle) -> Result<Vec<User>, String> {
    let users_file = get_users_file_path(app)?;
    
    if !users_file.exists() {
        return Ok(Vec::new());
    }
    
    let content = fs::read_to_string(&users_file)
        .map_err(|e| format!("Failed to read users file: {}", e))?;
    
    let users: Vec<User> = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse users file: {}", e))?;
    
    // Filter out users with empty password_hash (old format) - they need to be recreated
    // This handles migration from old users.json format
    let original_count = users.len();
    let valid_users: Vec<User> = users.into_iter()
        .filter(|u| !u.password_hash.is_empty())
        .collect();
    
    // If we filtered out any users, save the cleaned list
    if valid_users.len() < original_count {
        #[cfg(debug_assertions)]
        eprintln!("[User Management] Filtered out {} users with missing password_hash (old format). These users need to be recreated.", 
                  original_count - valid_users.len());
        // Save the cleaned list back to prevent future parsing errors
        if !valid_users.is_empty() {
            save_users(app, &valid_users)?;
        } else {
            // If all users were invalid, delete the file
            let _ = fs::remove_file(&users_file);
        }
    }
    
    Ok(valid_users)
}

/// Save users to file
fn save_users(app: &AppHandle, users: &[User]) -> Result<(), String> {
    let users_file = get_users_file_path(app)?;
    
    #[cfg(debug_assertions)]
    eprintln!("[User Management] Saving {} users to: {:?}", users.len(), users_file);
    
    let content = serde_json::to_string_pretty(users)
        .map_err(|e| {
            #[cfg(debug_assertions)]
            eprintln!("[User Management] Serialization failed: {}", e);
            format!("Failed to serialize users: {}", e)
        })?;
    
    #[cfg(debug_assertions)]
    eprintln!("[User Management] Serialized {} bytes", content.len());
    
    // Write then rename, so a crash never leaves a truncated users.json: it holds the chat key salts.
    let tmp_file = users_file.with_extension("json.tmp");
    fs::write(&tmp_file, content)
        .and_then(|_| fs::rename(&tmp_file, &users_file))
        .map_err(|e| {
            #[cfg(debug_assertions)]
            eprintln!("[User Management] File write failed: {} (path: {:?})", e, users_file);
            format!("Failed to write users file: {}", e)
        })?;
    
    #[cfg(debug_assertions)]
    eprintln!("[User Management] Users saved successfully");
    
    Ok(())
}

/// Get all users (public info only, no password hashes)
#[tauri::command]
pub async fn get_users(app: AppHandle) -> Result<Vec<UserPublic>, String> {
    let users = load_users(&app)?;
    
    Ok(users.into_iter().map(|u| UserPublic {
        id: u.id,
        name: u.name,
        created_at: u.created_at,
    }).collect())
}

/// Create a new user
#[tauri::command]
pub async fn create_user(
    app: AppHandle,
    session: State<'_, Session>,
    name: String,
    password: String,
) -> Result<UserPublic, String> {
    #[cfg(debug_assertions)]
    eprintln!("[User Management] Creating user: name='{}', password_len={}", name, password.len());
    
    // Validate name
    let name = name.trim();
    if name.is_empty() {
        #[cfg(debug_assertions)]
        eprintln!("[User Management] Validation failed: name is empty");
        return Err("User name cannot be empty".to_string());
    }
    if name.len() > 50 {
        #[cfg(debug_assertions)]
        eprintln!("[User Management] Validation failed: name too long ({})", name.len());
        return Err("User name is too long (max 50 characters)".to_string());
    }
    
    // Validate password
    if password.len() < 4 {
        #[cfg(debug_assertions)]
        eprintln!("[User Management] Validation failed: password too short ({})", password.len());
        return Err("Password must be at least 4 characters long".to_string());
    }
    // bcrypt ignores everything past 72 bytes, but the chat key uses the whole password: a longer
    // one would pass the password check with a wrong ending and then fail to open the chat history.
    if password.len() > 72 {
        return Err("Password is too long".to_string());
    }
    
    // Load existing users
    let mut users = load_users(&app).map_err(|e| {
        #[cfg(debug_assertions)]
        eprintln!("[User Management] Failed to load users: {}", e);
        e
    })?;
    
    #[cfg(debug_assertions)]
    eprintln!("[User Management] Loaded {} existing users", users.len());
    
    // Check for duplicate name
    if users.iter().any(|u| u.name.eq_ignore_ascii_case(name)) {
        #[cfg(debug_assertions)]
        eprintln!("[User Management] Validation failed: duplicate name '{}'", name);
        return Err("A user with this name already exists".to_string());
    }
    
    // Hash password
    #[cfg(debug_assertions)]
    eprintln!("[User Management] Hashing password...");
    let password_hash = hash(&password, DEFAULT_COST)
        .map_err(|e| {
            #[cfg(debug_assertions)]
            eprintln!("[User Management] Password hashing failed: {}", e);
            format!("Failed to hash password: {}", e)
        })?;
    
    // Create new user
    let user = User {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        password_hash,
        chat_key_salt: Uuid::new_v4().to_string(),
        language: "en".to_string(), // Default to English
        created_at: Utc::now().to_rfc3339(),
    };
    let chat_key = derive_chat_key(&password, &user.chat_key_salt)?;
    
    #[cfg(debug_assertions)]
    eprintln!("[User Management] Created user: id='{}', name='{}'", user.id, user.name);
    
    // Add to users list
    users.push(user.clone());
    
    // Save users
    save_users(&app, &users).map_err(|e| {
        #[cfg(debug_assertions)]
        eprintln!("[User Management] Failed to save users: {}", e);
        e
    })?;
    
    #[cfg(debug_assertions)]
    eprintln!("[User Management] User created successfully: id='{}'", user.id);
    
    // The creator just chose the password, so the new profile starts unlocked.
    session.unlock(&user.id, chat_key);
    
    // Return public user info
    Ok(UserPublic {
        id: user.id,
        name: user.name,
        created_at: user.created_at,
    })
}

/// Verify password for a user. On success the profile is unlocked for this run.
#[tauri::command]
pub async fn verify_password(
    app: AppHandle,
    session: State<'_, Session>,
    user_id: String,
    password: String,
) -> Result<bool, String> {
    let mut users = load_users(&app)?;
    
    let user = users.iter_mut()
        .find(|u| u.id == user_id)
        .ok_or_else(|| "User not found".to_string())?;
    
    if !verify(&password, &user.password_hash)
        .map_err(|e| format!("Failed to verify password: {}", e))?
    {
        return Ok(false);
    }
    
    let salt_added = user.chat_key_salt.is_empty();
    if salt_added {
        user.chat_key_salt = Uuid::new_v4().to_string();
    }
    let chat_key = derive_chat_key(&password, &user.chat_key_salt)?;
    if salt_added {
        save_users(&app, &users)?;
    }
    session.unlock(&user_id, chat_key);
    Ok(true)
}

/// Get the profile unlocked in this run, if any
#[tauri::command]
pub async fn get_current_user(session: State<'_, Session>) -> Result<Option<String>, String> {
    Ok(session.user_id())
}

/// Set the current profile. A profile can only be selected after its password was verified;
/// None locks the session (logout or switching profile).
#[tauri::command]
pub async fn set_current_user(session: State<'_, Session>, user_id: Option<String>) -> Result<(), String> {
    match user_id {
        Some(id) => session.chat_key(&id).map(|_| ()),
        None => {
            session.lock();
            Ok(())
        }
    }
}

/// Load chat history for the unlocked user (single chat).
#[tauri::command]
pub async fn load_user_chat(
    app: AppHandle,
    session: State<'_, Session>,
    user_id: String,
) -> Result<Vec<ChatMessage>, String> {
    let key = session.chat_key(&user_id)?;
    migrate_multi_chat_to_single_if_needed(&app, &user_id)?;
    let chat_file = get_chat_history_path(&app, &user_id)?;
    if chat_file.exists() {
        let data = fs::read(&chat_file)
            .map_err(|e| format!("Failed to read chat history: {}", e))?;
        return decrypt_chat(&key, &user_id, &data);
    }
    let legacy = get_legacy_chat_history_path(&app, &user_id)?;
    if !legacy.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&legacy)
        .map_err(|e| format!("Failed to read chat history: {}", e))?;
    let messages: Vec<ChatMessage> = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse chat history: {}", e))?;
    write_chat_file(&app, &key, &user_id, &messages)?;
    Ok(messages)
}

/// Save chat history for the unlocked user (single chat), encrypted with the profile's key.
#[tauri::command]
pub async fn save_user_chat(
    app: AppHandle,
    session: State<'_, Session>,
    user_id: String,
    messages: Vec<ChatMessage>,
) -> Result<(), String> {
    let key = session.chat_key(&user_id)?;
    migrate_multi_chat_to_single_if_needed(&app, &user_id)?;
    write_chat_file(&app, &key, &user_id, &messages)
}

/// Delete all chat history for a user.
#[tauri::command]
pub async fn delete_user_chat(app: AppHandle, user_id: String) -> Result<(), String> {
    let users = load_users(&app)?;
    if !users.iter().any(|u| u.id == user_id) {
        return Err("User not found".to_string());
    }
    migrate_multi_chat_to_single_if_needed(&app, &user_id)?;
    for chat_file in [get_chat_history_path(&app, &user_id)?, get_legacy_chat_history_path(&app, &user_id)?] {
        if chat_file.exists() {
            fs::remove_file(&chat_file)
                .map_err(|e| format!("Failed to delete chat history: {}", e))?;
        }
    }
    let user_dir = get_user_dir_path(&app, &user_id)?;
    let list_path = user_dir.join("chat_list.json");
    if list_path.exists() {
        let _ = fs::remove_file(&list_path);
    }
    let chats_dir = user_dir.join("chats");
    if chats_dir.exists() {
        if let Ok(entries) = fs::read_dir(&chats_dir) {
            for e in entries.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
        let _ = fs::remove_dir(&chats_dir);
    }
    Ok(())
}

/// Delete the unlocked user and their data
#[tauri::command]
pub async fn delete_user(app: AppHandle, session: State<'_, Session>, user_id: String) -> Result<(), String> {
    session.chat_key(&user_id)?;
    
    // Load users
    let mut users = load_users(&app)?;
    
    // Find user index
    let index = users.iter()
        .position(|u| u.id == user_id)
        .ok_or_else(|| "User not found".to_string())?;
    
    // Remove user
    users.remove(index);
    
    // Save updated users list
    save_users(&app, &users)?;
    session.lock();

    // Delete user directory and all its contents
    let user_dir = get_user_dir_path(&app, &user_id)?;
    if user_dir.exists() {
        fs::remove_dir_all(&user_dir)
            .map_err(|e| format!("Failed to delete user directory: {}", e))?;
    }

    Ok(())
}

/// Get user's language preference
#[tauri::command]
pub async fn get_user_language(app: AppHandle, user_id: String) -> Result<Option<String>, String> {
    let users = load_users(&app)?;
    
    let user = users.iter()
        .find(|u| u.id == user_id)
        .ok_or_else(|| "User not found".to_string())?;
    
    Ok(Some(user.language.clone()))
}

/// Set user's language preference
#[tauri::command]
pub async fn set_user_language(app: AppHandle, user_id: String, language: String) -> Result<(), String> {
    let mut users = load_users(&app)?;
    
    let user = users.iter_mut()
        .find(|u| u.id == user_id)
        .ok_or_else(|| "User not found".to_string())?;
    
    user.language = language;
    
    save_users(&app, &users)?;
    
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: &str = "5f0c2b9e-1d4a-4c8e-9b7a-3e2f1a0d6c55";

    fn messages() -> Vec<ChatMessage> {
        vec![ChatMessage {
            role: "user".to_string(),
            content: "I have been feeling low".to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        }]
    }

    #[test]
    fn chat_round_trips_and_is_not_stored_in_plaintext() {
        let key = derive_chat_key("hunter22", SALT).unwrap();
        let data = encrypt_chat(&key, "alice", &messages()).unwrap();

        assert!(!String::from_utf8_lossy(&data).contains("feeling low"));
        assert_eq!(decrypt_chat(&key, "alice", &data).unwrap()[0].content, "I have been feeling low");
    }

    #[test]
    fn chat_cannot_be_read_with_another_password_or_by_another_profile() {
        let key = derive_chat_key("hunter22", SALT).unwrap();
        let data = encrypt_chat(&key, "alice", &messages()).unwrap();

        let wrong_password = derive_chat_key("hunter23", SALT).unwrap();
        assert!(decrypt_chat(&wrong_password, "alice", &data).is_err());
        assert!(decrypt_chat(&key, "bob", &data).is_err());
        assert!(decrypt_chat(&key, "alice", &data[..NONCE_LEN - 1]).is_err());
    }

    #[test]
    fn session_releases_the_key_only_for_the_unlocked_profile() {
        let session = Session::default();
        assert!(session.chat_key("alice").is_err());

        session.unlock("alice", [7; 32]);
        assert_eq!(session.chat_key("alice").unwrap(), [7; 32]);
        assert!(session.chat_key("bob").is_err());

        session.lock();
        assert!(session.chat_key("alice").is_err());
        assert_eq!(session.user_id(), None);
    }
}
