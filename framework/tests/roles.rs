//! `define_roles!` permission semantics: a permission check must only pass
//! for permissions a role actually declares (or an admin role). No implicit
//! grants — in particular the empty string must never act as a wildcard that
//! every role holds.

use full_stack_engine::define_roles;
use full_stack_engine::prelude::Role;

define_roles! {
    (Admin,   "admin",   ["all"]),
    (Manager, "manager", ["users.read", "users.write", "crm.*"]),
    (Clerk,   "clerk",   ["users.read", "crm.read"]),
    (Seller,  "seller",  ["crm.*"]),
    (Auditor, "auditor", ["users.read", "audit.read"]),
    (User,    "user",    []),
    (None,    "none",    ["none"]),
}

#[test]
fn declared_permissions_gate_correctly() {
    assert!(AppRole::Admin.has_permission("anything"));
    assert!(AppRole::Manager.has_permission("users.read"));
    assert!(!AppRole::Manager.has_permission("products.write"));
    assert!(!AppRole::User.has_permission("users.read"));
}

#[test]
fn empty_permission_string_is_not_a_wildcard() {
    // A `require_permission("")` call (e.g. from a bug or an empty config
    // value) must not silently grant access to every logged-in role.
    assert!(!AppRole::User.has_permission(""));
    assert!(!AppRole::Manager.has_permission(""));
    assert!(!AppRole::None.has_permission(""));
    // Admin passes everything by definition.
    assert!(AppRole::Admin.has_permission(""));
}

#[test]
fn unknown_role_strings_map_to_the_none_role() {
    assert!(AppRole::from_role_str("nonsense").is_none());
    assert!(AppRole::from_role_str("ADMIN").is_admin());
}

#[test]
fn a_wildcard_grants_one_modules_permissions_only() {
    assert!(AppRole::Manager.has_permission("crm.read"));
    assert!(AppRole::Manager.has_permission("crm.deals.write"));
    assert!(!AppRole::Manager.has_permission("crm"));
    assert!(!AppRole::Manager.has_permission("crm."));
    assert!(!AppRole::Manager.has_permission("crmx.read"));
    assert!(!AppRole::Manager.has_permission("shop.read"));
    assert!(!AppRole::Manager.has_permission("*"));
}

#[test]
fn input_role_names_parse_fallibly() {
    // What a form submits: an unknown name is `None` — an input error for the
    // caller — never a panic and never quietly the no-access role.
    assert_eq!(AppRole::try_from_role_str("manager"), Some(AppRole::Manager));
    assert_eq!(AppRole::try_from_role_str(" Manager "), Some(AppRole::Manager));
    assert_eq!(AppRole::try_from_role_str("none"), Some(AppRole::None));
    assert_eq!(AppRole::try_from_role_str("nonsense"), None);
    assert_eq!(AppRole::try_from_role_str(""), None);
    // Database values keep the infallible fallback.
    assert_eq!(AppRole::from_role_str("nonsense"), AppRole::None);
    assert_eq!("nonsense".parse::<AppRole>(), Ok(AppRole::None));
}

#[test]
fn a_role_is_covered_only_by_one_holding_all_its_permissions() {
    // Subsets are covered.
    assert!(AppRole::Clerk.is_covered_by(&AppRole::Manager));
    assert!(AppRole::User.is_covered_by(&AppRole::Manager));
    assert!(AppRole::None.is_covered_by(&AppRole::User));
    assert!(AppRole::Manager.is_covered_by(&AppRole::Manager));
    // One permission too many is not.
    assert!(!AppRole::Auditor.is_covered_by(&AppRole::Manager));
    assert!(!AppRole::Manager.is_covered_by(&AppRole::Clerk));
    // A wildcard needs the same wildcard: `crm.read` does not cover `crm.*`.
    assert!(AppRole::Seller.is_covered_by(&AppRole::Manager));
    assert!(!AppRole::Seller.is_covered_by(&AppRole::Clerk));
    // Only an admin covers an admin role, and an admin covers everything.
    assert!(!AppRole::Admin.is_covered_by(&AppRole::Manager));
    for role in AppRole::all() {
        assert!(role.is_covered_by(&AppRole::Admin), "{role}");
    }
}

#[test]
fn the_default_role_type_covers_like_define_roles() {
    use full_stack_engine::prelude::DefaultRole;
    assert!(DefaultRole::User.is_covered_by(&DefaultRole::User));
    assert!(!DefaultRole::Admin.is_covered_by(&DefaultRole::User));
    assert!(DefaultRole::Admin.is_covered_by(&DefaultRole::Admin));
    assert_eq!(DefaultRole::try_from_role_str("ADMIN"), Some(DefaultRole::Admin));
    assert_eq!(DefaultRole::try_from_role_str("root"), None);
}
