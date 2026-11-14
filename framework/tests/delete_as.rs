//! `models::delete_as`: a hand-written service deleting a model's row goes
//! through the same rules as the generated delete route — the role's
//! permission, the scope (owner, `scope`, a nested model's parent), the
//! `can_delete` lock and the before/after hooks — instead of around them.

#![deny(warnings)]
#![allow(dead_code)]

use std::sync::Mutex;

use full_stack_engine::models::{
    self, AppError, AppResult, Cond, CurrentUser, Db, ModelHooks, delete_as,
};
use full_stack_engine::prelude::{insert, model};
use full_stack_engine::define_roles;
use sqlx::SqlitePool;

define_roles! {
    (Admin, "admin", ["all"]),
    (Editor, "editor", ["memos.read", "memos.write", "binders.read", "binders.write"]),
    (Reader, "reader", ["memos.read", "binders.read"]),
    (None, "none", ["none"]),
}

/// A memo belongs to its author (`owner`) and is locked once `locked`.
#[model(owner = author_id, hooks)]
struct Memo {
    id: i64,
    author_id: i64,
    title: String,
    #[orm(default = false)]
    locked: bool,
}

/// What the delete hooks saw, in order — each test uses its own titles.
static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn seen(title: &str) -> Vec<String> {
    SEEN.lock()
        .unwrap()
        .iter()
        .filter(|line| line.ends_with(title))
        .cloned()
        .collect()
}

impl ModelHooks for Memo {
    async fn can_delete(&self, _db: &Db, _user: &CurrentUser) -> AppResult<bool> {
        Ok(!self.locked)
    }

    async fn before_delete(&self, db: &Db, _user: &CurrentUser) -> AppResult<()> {
        // The row is still there for cleanup to read.
        let there = Memo::fetch(db, self.id).await?.is_some();
        SEEN.lock()
            .unwrap()
            .push(format!("before(there={there}) {}", self.title));
        Ok(())
    }

    async fn after_delete(self, _db: &Db, _user: &CurrentUser) -> AppResult<()> {
        SEEN.lock().unwrap().push(format!("after {}", self.title));
        Ok(())
    }
}

/// Binders are visible to their owner only (admins: all).
#[model(hooks)]
struct Binder {
    id: i64,
    owner_id: i64,
    name: String,
}

impl ModelHooks for Binder {
    async fn scope(_db: &Db, user: &CurrentUser) -> AppResult<Option<Cond>> {
        if user.is_admin() {
            return Ok(None);
        }
        Ok(Some(Binder::OWNER_ID.eq(user.id())))
    }
}

/// Nested under its binder: visible only where the binder is.
#[model(parent = binder_id)]
struct Sheet {
    id: i64,
    #[orm(references(Binder, on_delete = cascade))]
    binder_id: i64,
    name: String,
}

async fn db() -> SqlitePool {
    SqlitePool::connect(env!("DATABASE_URL")).await.unwrap()
}

async fn memo(db: &SqlitePool, author: i64, title: &str, locked: bool) -> i64 {
    insert!(
        Memo,
        db,
        author_id = author,
        title = title.to_string(),
        locked = locked
    )
    .await
    .unwrap()
    .id
}

async fn exists(db: &SqlitePool, id: i64) -> bool {
    Memo::fetch(db, id).await.unwrap().is_some()
}

#[actix_web::test]
async fn delete_as_applies_the_permission_scope_lock_and_hooks() {
    let db = db().await;
    let editor = CurrentUser::new(1, &AppRole::Editor);
    let other_editor = CurrentUser::new(2, &AppRole::Editor);
    let reader = CurrentUser::new(1, &AppRole::Reader);

    // No write permission: refused before anything is looked at.
    let id = memo(&db, 1, "da-perm", false).await;
    let err = delete_as::<Memo>(&db, &reader, id).await.unwrap_err();
    assert!(matches!(err, AppError::NoAuth), "{err:?}");
    assert!(exists(&db, id).await);

    // Someone else's memo is out of scope: not found, as on the route.
    let err = delete_as::<Memo>(&db, &other_editor, id).await.unwrap_err();
    assert!(matches!(err, AppError::NotFound(_)), "{err:?}");
    assert!(exists(&db, id).await);
    let err = delete_as::<Memo>(&db, &editor, i64::MAX).await.unwrap_err();
    assert!(matches!(err, AppError::NotFound(_)), "{err:?}");

    // Locked: `can_delete` refuses, the row stays, no hook ran.
    let locked = memo(&db, 1, "da-locked", true).await;
    let err = delete_as::<Memo>(&db, &editor, locked).await.unwrap_err();
    assert!(matches!(err, AppError::NoAuth), "{err:?}");
    assert!(exists(&db, locked).await);
    assert!(seen("da-locked").is_empty());

    // The author deletes their own: both hooks ran, in order, with the row.
    delete_as::<Memo>(&db, &editor, id).await.unwrap();
    assert!(!exists(&db, id).await);
    assert_eq!(seen("da-perm"), ["before(there=true) da-perm", "after da-perm"]);
}

#[actix_web::test]
async fn a_nested_row_is_scoped_by_its_parent() {
    let db = db().await;
    let owner = CurrentUser::new(10, &AppRole::Editor);
    let stranger = CurrentUser::new(11, &AppRole::Editor);
    let binder = insert!(Binder, &db, owner_id = 10, name = "da-binder".to_string())
        .await
        .unwrap()
        .id;
    let sheet = insert!(Sheet, &db, binder_id = binder, name = "da-sheet".to_string())
        .await
        .unwrap()
        .id;

    // The stranger can't see the binder, so not the sheet in it either —
    // even with no parent id given.
    let err = delete_as::<Sheet>(&db, &stranger, sheet).await.unwrap_err();
    assert!(matches!(err, AppError::NotFound(_)), "{err:?}");
    assert!(Sheet::fetch(&db, sheet).await.unwrap().is_some());

    delete_as::<Sheet>(&db, &owner, sheet).await.unwrap();
    assert!(Sheet::fetch(&db, sheet).await.unwrap().is_none());
    // The model's metadata is what was used: the same permission base.
    assert_eq!(
        models::model("sheets").unwrap().write_permission(),
        "binders.write"
    );
}
