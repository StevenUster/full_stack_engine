/// Macro that generates an `AppRole` enum with all trait impls from a single definition.
///
/// One role must be declared with `["none"]`: a role name read back from the
/// database that no role has (a renamed or removed role) falls back to it, and
/// a role set without one does not compile —
///
/// ```
/// full_stack_engine::define_roles! {
///     (Admin, "admin", ["all"]),
///     (Editor, "editor", ["posts.read", "posts.write"]),
///     (None, "none", ["none"]),
/// }
/// ```
///
/// ```compile_fail
/// // No `["none"]` role: a compile error, not a panic on the first unknown name.
/// full_stack_engine::define_roles! {
///     (Admin, "admin", ["all"]),
///     (Editor, "editor", ["posts.read", "posts.write"]),
/// }
/// ```
#[macro_export]
macro_rules! define_roles {
    ( $( ($variant:ident, $str:literal, [ $($perm:literal),* $(,)? ]) ),+ $(,)? ) => {

        #[derive(
            $crate::prelude::Serialize,
            $crate::prelude::Deserialize,
            Debug, Clone, Copy, PartialEq, Eq,
            ::sqlx::Type,
        )]
        #[sqlx(rename_all = "lowercase")]
        #[serde(rename_all = "lowercase")]
        pub enum AppRole {
            $( $variant ),+
        }

        impl AppRole {
            /// What a role name no role has falls back to in `from_role_str`:
            /// the first role declared with `["none"]`. Evaluated at compile
            /// time — a role set without one does not build, rather than
            /// panicking the first time an unknown name is read.
            const NO_ACCESS: Self = {
                let mut found: ::core::option::Option<Self> = ::core::option::Option::None;
                $(
                    if found.is_none() && $crate::roles::declares(&[$($perm),*], "none") {
                        found = ::core::option::Option::Some(Self::$variant);
                    }
                )+
                match found {
                    ::core::option::Option::Some(role) => role,
                    ::core::option::Option::None => panic!(
                        "define_roles! needs a no-access role, e.g. `(None, \"none\", [\"none\"])`: \
                         a role name no role has (a stale database value) falls back to it"
                    ),
                }
            };

            /// Inherent mirror of `Role::as_str`, so ORM-generated code (and
            /// call sites without the `Role` trait in scope) can use it.
            pub fn as_str(&self) -> &'static str {
                match self {
                    $( Self::$variant => $str ),+
                }
            }

            pub fn all() -> &'static [Self] {
                &[ $( Self::$variant ),+ ]
            }

            pub fn all_roles() -> Vec<$crate::prelude::serde_json::Value> {
                Self::all()
                    .iter()
                    .map(|r| {
                        let s = <Self as $crate::prelude::Role>::as_str(r);
                        $crate::prelude::serde_json::json!({
                            "value": s,
                            "label": s[..1].to_uppercase() + &s[1..],
                        })
                    })
                    .collect()
            }
        }

        impl $crate::prelude::Role for AppRole {
            fn as_str(&self) -> &str {
                match self {
                    $( Self::$variant => $str ),+
                }
            }

            fn all() -> &'static [Self] {
                &[ $( Self::$variant ),+ ]
            }

            fn from_role_str(s: &str) -> Self {
                <Self as $crate::prelude::Role>::try_from_role_str(s).unwrap_or(Self::NO_ACCESS)
            }

            fn try_from_role_str(s: &str) -> ::core::option::Option<Self> {
                match s.trim().to_lowercase().as_str() {
                    $( $str => ::core::option::Option::Some(Self::$variant), )+
                    _ => ::core::option::Option::None,
                }
            }

            fn is_admin(&self) -> bool {
                match self {
                    $( Self::$variant => [$($perm),*].contains(&"all") ),+
                }
            }

            fn is_none(&self) -> bool {
                match self {
                    $( Self::$variant => [$($perm),*].contains(&"none") ),+
                }
            }

            fn is_covered_by(&self, actor: &Self) -> bool {
                if <Self as $crate::prelude::Role>::is_admin(actor) { return true; }
                // `all` is not a permission `has_permission` can be asked
                // for; only an admin covers an admin role.
                if <Self as $crate::prelude::Role>::is_admin(self) { return false; }
                let declared: &[&str] = match self {
                    $( Self::$variant => &[$($perm),*] ),+
                };
                // A wildcard (`crm.*`) is covered only by the same wildcard:
                // `has_permission("crm.*")` matches nothing narrower.
                declared
                    .iter()
                    .all(|p| *p == "none" || <Self as $crate::prelude::Role>::has_permission(actor, p))
            }

            fn has_permission(&self, permission: &str) -> bool {
                if <Self as $crate::prelude::Role>::is_admin(self) { return true; }
                // Slice lookup instead of `matches!`: it works for roles with
                // an empty permission list, and grants exactly the declared
                // permissions — nothing (in particular not the empty string)
                // passes implicitly.
                let declared: &[&str] = match self {
                    $( Self::$variant => &[$($perm),*] ),+
                };
                // `"crm.*"` grants every `crm.<something>` — a whole
                // module's permissions in one entry.
                declared
                    .iter()
                    .any(|d| $crate::roles::entry_grants(d, permission))
            }
        }

        // Forces `NO_ACCESS` to be evaluated even in a crate that never calls
        // `from_role_str`, so a missing no-access role is always a build error.
        const _: () = {
            let _ = AppRole::NO_ACCESS;
        };

        impl std::fmt::Display for AppRole {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", <Self as $crate::prelude::Role>::as_str(self))
            }
        }

        // Never fails: unknown strings map to the no-access role, so a role
        // read back from the database can't take the app down. Required for
        // `#[orm(text)]` columns, which decode via `FromStr`. Input from a
        // person goes through `Role::try_from_role_str` instead.
        impl std::str::FromStr for AppRole {
            type Err = ::std::string::String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Ok(<Self as $crate::prelude::Role>::from_role_str(s))
            }
        }
    };
}

/// Whether one declared permission entry grants `permission`: the same name,
/// or a wildcard `"crm.*"` for any `crm.<something>`. `"crm.*"` doesn't grant
/// `"crm"`, `"crm."`, `"crmx.read"` or the empty string.
///
/// The one definition of matching, shared by `define_roles!` and
/// [`Grants`](crate::grants::Grants). Not part of the public API.
#[doc(hidden)]
#[must_use]
pub fn entry_grants(entry: &str, permission: &str) -> bool {
    entry == permission
        || entry.strip_suffix(".*").is_some_and(|base| {
            permission
                .strip_prefix(base)
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|rest| !rest.is_empty())
        })
}

/// Whether `permissions` contains `wanted` — a `const fn`, so `define_roles!`
/// can find its no-access role at compile time. Not part of the public API.
#[doc(hidden)]
#[must_use]
pub const fn declares(permissions: &[&str], wanted: &str) -> bool {
    let wanted = wanted.as_bytes();
    let mut i = 0;
    while i < permissions.len() {
        let candidate = permissions[i].as_bytes();
        if candidate.len() == wanted.len() {
            let mut j = 0;
            while j < wanted.len() && candidate[j] == wanted[j] {
                j += 1;
            }
            if j == wanted.len() {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{declares, entry_grants};

    #[test]
    fn entries_grant_exact_names_and_wildcards() {
        assert!(entry_grants("crm.read", "crm.read"));
        assert!(entry_grants("crm.*", "crm.read"));
        assert!(entry_grants("crm.*", "crm.contacts.write"));
        for not in ["crm", "crm.", "crmx.read", ""] {
            assert!(!entry_grants("crm.*", not), "{not}");
        }
        assert!(!entry_grants("crm.read", "crm.write"));
        assert!(!entry_grants("", "crm.read"));
    }

    #[test]
    fn declares_matches_whole_entries_only() {
        assert!(declares(&["users.read", "none"], "none"));
        assert!(!declares(&["users.read"], "none"));
        assert!(!declares(&[], "none"));
        // Neither a prefix nor an extension of the wanted entry matches.
        assert!(!declares(&["non"], "none"));
        assert!(!declares(&["nones"], "none"));
    }
}
