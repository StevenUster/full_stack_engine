//! The boot check of the grant options: what no single `#[model]` can see
//! — a scope column naming a model that isn't an access scope, a `within`
//! chain that goes round, a `no_grants` model sharing its permission with a
//! grantable one, a nested model under a scope with its own permission, a
//! `scoped_through` naming a model that isn't its scope row model, or
//! clashing with its column.
//!
//! Its own test binary: one broken setup fails every `TestApp` built in it.

#![deny(warnings)]

use full_stack_engine::prelude::model;
use full_stack_engine::testing::TestApp;
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};

define_roles! {
    (Admin, "admin", ["all"]),
    (None, "none", ["none"]),
}

/// Not an access scope.
#[model]
pub struct GcPlain {
    pub id: i64,
    pub name: String,
}

#[model(scoped_by = plain_id)]
pub struct GcBadScoped {
    pub id: i64,
    #[orm(references(GcPlain, on_delete = restrict))]
    pub plain_id: i64,
}

#[model(access_scope(within = b_id))]
pub struct GcLoopA {
    pub id: i64,
    #[orm(references(GcLoopB, on_delete = restrict))]
    pub b_id: i64,
}

#[model(access_scope(within = a_id))]
pub struct GcLoopB {
    pub id: i64,
    #[orm(references(GcLoopA, on_delete = restrict))]
    pub a_id: i64,
}

#[model(no_grants, permission = "gc_shared")]
pub struct GcSecret {
    pub id: i64,
    pub name: String,
}

#[model(permission = "gc_shared")]
pub struct GcOpen {
    pub id: i64,
    pub name: String,
}

#[model(access_scope)]
pub struct GcCompany {
    pub id: i64,
    pub name: String,
}

#[model(parent = company_id, permission = "gc_own")]
pub struct GcDepartment {
    pub id: i64,
    #[orm(references(GcCompany, on_delete = cascade))]
    pub company_id: i64,
    pub name: String,
}

#[model]
pub struct GcHolder {
    pub id: i64,
    pub name: String,
}

/// Names a scope row model that hangs under another model.
#[model(scoped_through = GcStray)]
pub struct GcThrough {
    pub id: i64,
    pub name: String,
}

#[model(parent = holder_id, scoped_by = company_id)]
pub struct GcStray {
    pub id: i64,
    #[orm(references(GcHolder, on_delete = cascade))]
    pub holder_id: i64,
    #[orm(references(GcCompany, on_delete = restrict))]
    pub company_id: i64,
}

/// Has a column named like its scope rows' scope column.
#[model(scoped_through = GcClashRow)]
pub struct GcClash {
    pub id: i64,
    #[orm(references(GcCompany, on_delete = restrict))]
    pub company_id: i64,
}

#[model(parent = clash_id, scoped_by = company_id)]
pub struct GcClashRow {
    pub id: i64,
    #[orm(references(GcClash, on_delete = cascade))]
    pub clash_id: i64,
    #[orm(references(GcCompany, on_delete = restrict))]
    pub company_id: i64,
}

#[actix_web::test]
async fn every_grant_setup_problem_is_reported_at_boot() {
    let app = FrameworkApp::new()
        .theme(Theme::new(
            serde_json::from_value(serde_json::json!({ "name": "test" })).unwrap(),
        ))
        .models::<AppRole>();
    let Err(problems) = TestApp::try_new(app).await else {
        panic!("a broken grant setup must not boot");
    };
    for expected in [
        "GcBadScoped: scoped_by column `plain_id` must reference a #[model(access_scope)] struct",
        "GcLoopA: access_scope(within = ...) goes round in a circle",
        "GcLoopB: access_scope(within = ...) goes round in a circle",
        "GcSecret: no_grants, but `GcOpen` shares its permission `gc_shared`",
        "GcDepartment: a model nested under the access-scoped `GcCompany` shares its permission",
        "GcThrough: scoped_through `gc_strays` must be a model nested under GcThrough",
        "GcClash: has a column `company_id` of its own",
    ] {
        assert!(
            problems.contains(expected),
            "missing `{expected}` in:\n{problems}"
        );
    }
}
