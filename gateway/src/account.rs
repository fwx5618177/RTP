//! Account fields shared by HTTP requests and offline imports.
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Profile {
    pub username: Option<String>,
    pub email: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub phone: Option<String>,
    pub is_active: Option<bool>,
}

impl Profile {
    pub fn is_valid(&self) -> bool {
        let valid_text = |s: &Option<String>, max| {
            s.as_ref()
                .is_none_or(|v| v.len() <= max && !v.contains('\0'))
        };
        valid_text(&self.username, 64)
            && valid_text(&self.phone, 20)
            && valid_text(&self.first_name, 128)
            && valid_text(&self.last_name, 128)
            && valid_text(&self.email, 254)
            && self.username.as_ref().is_none_or(|v| !v.trim().is_empty())
            && self.email.as_ref().is_none_or(|v| {
                !v.contains(char::is_whitespace)
                    && v.split_once('@').is_some_and(|(a, b)| {
                        !a.is_empty()
                            && b.contains('.')
                            && !b.contains('@')
                            && !b.starts_with('.')
                            && !b.ends_with('.')
                    })
            })
    }
}

pub fn uuid() -> String {
    let mut bytes = rand::random::<[u8; 16]>();
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let s = format!("{:032x}", u128::from_be_bytes(bytes));
    format!(
        "{}-{}-{}-{}-{}",
        &s[..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..]
    )
}

/// Public profile. A credential hash is never part of this record.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: i64,
    pub uuid: String,
    pub username: String,
    pub email: String,
    pub first_name: String,
    pub last_name: String,
    pub full_name: String,
    pub phone: Option<String>,
    pub is_active: bool,
    pub roles: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_login_at: Option<String>,
}
