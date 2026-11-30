use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use redis::aio::MultiplexedConnection;
use sqlx::PgPool;

use crate::storage::Storage;

/// Shared by every handler. Cloning is cheap: each field is a handle.
#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub redis: MultiplexedConnection,
    pub storage: Storage,
    pub jwt_secret: Arc<str>,
    undo: Arc<Mutex<HashMap<i64, Vec<i64>>>>,
}

/// The three outcomes of popping an undo list. `NoList` and `Empty` differ, and
/// the route handles each separately.
pub enum UndoPop {
    NoList,
    Empty,
    Last(i64),
}

impl AppState {
    pub fn new(db: PgPool, redis: MultiplexedConnection, storage: Storage, jwt: &str) -> Self {
        Self {
            db,
            redis,
            storage,
            jwt_secret: Arc::from(jwt),
            undo: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn push_undo(&self, user_id: i64, todo_id: i64) {
        // The lock is never held across a panic, so a poisoned lock means a bug.
        let mut lists = self.undo.lock().expect("undo lock poisoned");
        lists.entry(user_id).or_default().push(todo_id);
    }

    pub fn pop_undo(&self, user_id: i64) -> UndoPop {
        let mut lists = self.undo.lock().expect("undo lock poisoned");
        match lists.get_mut(&user_id) {
            None => UndoPop::NoList,
            Some(list) => list.pop().map_or(UndoPop::Empty, UndoPop::Last),
        }
    }
}
