use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub trait Role:
    Send + Sync + Clone + std::fmt::Debug + Serialize + DeserializeOwned + 'static
{
    fn as_str(&self) -> &str;
    /// The role named `s`, or the no-access role for a name no role has —
    /// for a value read back from the database, where an unknown name must
    /// neither grant anything nor take the app down.
    ///
    /// For anything a person typed or a form submitted, use
    /// [`Role::try_from_role_str`]: there an unknown name is an input error,
    /// not "no access".
    fn from_role_str(s: &str) -> Self;
    /// The role named `s` (trimmed, case-insensitive), or `None` when no role
    /// has that name.
    #[must_use]
    fn try_from_role_str(s: &str) -> Option<Self> {
        let wanted = s.trim();
        Self::all()
            .iter()
            .find(|role| role.as_str().eq_ignore_ascii_case(wanted))
            .cloned()
    }
    fn is_admin(&self) -> bool;
    fn is_none(&self) -> bool;
    fn has_permission(&self, permission: &str) -> bool;
    /// Whether `actor` holds every permission this role carries — whether
    /// `actor` may hand this role out (or manage an account that has it)
    /// without granting more than it has itself. An admin covers every role.
    ///
    /// The default knows nothing about the role's permissions, so it fails
    /// closed: only an admin covers anything. `define_roles!` implements the
    /// real subset check from the declared permission lists.
    #[must_use]
    fn is_covered_by(&self, actor: &Self) -> bool {
        actor.is_admin()
    }
    /// Every role, in declaration order — lets generic code (e.g. the auth
    /// module's user admin) offer a role dropdown without knowing the enum.
    fn all() -> &'static [Self]
    where
        Self: Sized;
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum DefaultRole {
    Admin,
    User,
    None,
}

impl Role for DefaultRole {
    fn as_str(&self) -> &str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
            Self::None => "none",
        }
    }

    fn from_role_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "admin" => Self::Admin,
            "user" => Self::User,
            _ => Self::None,
        }
    }

    fn is_admin(&self) -> bool {
        matches!(self, Self::Admin)
    }

    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    fn has_permission(&self, _permission: &str) -> bool {
        self.is_admin()
    }

    /// Only `Admin` carries permissions, so every other role is covered by
    /// anyone and `Admin` only by an admin.
    fn is_covered_by(&self, actor: &Self) -> bool {
        actor.is_admin() || !self.is_admin()
    }

    fn all() -> &'static [Self] {
        &[Self::Admin, Self::User, Self::None]
    }
}

impl std::fmt::Display for DefaultRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for DefaultRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_role_str(s))
    }
}

impl From<String> for DefaultRole {
    fn from(s: String) -> Self {
        Self::from_role_str(&s)
    }
}

impl From<&str> for DefaultRole {
    fn from(s: &str) -> Self {
        Self::from_role_str(s)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(bound(deserialize = "R: Role"))]
pub struct User<R: Role> {
    pub id: i64,
    pub email: String,
    /// Argon2 hash. Never serialized: a `User` dropped into a template
    /// context or JSON response must not leak credential material (template
    /// contexts are additionally embedded verbatim into the page as
    /// `__fse-props__` JSON).
    #[serde(skip_serializing, default)]
    pub password: String,
    pub role: R,
    pub created_at: NaiveDateTime,
    #[serde(default = "default_true")]
    pub is_verified: bool,
    /// Single-use secret; never serialized, same reasoning as `password`.
    #[serde(skip_serializing, default)]
    pub verification_token: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Serialize)]
pub struct TableHeader {
    pub label: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

#[derive(Serialize)]
pub struct TableAction {
    pub label: String,
    pub action: String,
    pub method: String,
}

#[derive(Serialize)]
pub struct Table<T: Serialize> {
    pub headers: Vec<TableHeader>,
    pub rows: Vec<T>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<TableAction>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_never_serializes_credential_material() {
        let user = User::<DefaultRole> {
            id: 1,
            email: "a@b.c".to_string(),
            password: "$argon2id$secret-hash".to_string(),
            role: DefaultRole::User,
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc(),
            is_verified: true,
            verification_token: Some("secret-token".to_string()),
        };

        // A `User` placed into a template context ends up embedded in the
        // page (page-props JSON), so the hash and single-use tokens must
        // never survive serialization.
        let json = serde_json::to_value(&user).unwrap();
        assert!(
            json.get("password").is_none(),
            "password hash must not serialize"
        );
        assert!(
            json.get("verification_token").is_none(),
            "verification token must not serialize"
        );
        assert_eq!(json["email"], "a@b.c");
        assert_eq!(json["id"], 1);
    }
}
