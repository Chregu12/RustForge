//! Exclusive savepoints on the transaction's pinned session. A sibling future
//! in `join!` runs on the same task, but must not join a pending savepoint.
use super::{
    in_transaction, is_sqlserver, statement_operation, with_transaction, TxnState, ASYNC_TXN,
};
use std::{cell::RefCell, future::Future, sync::Arc};

tokio::task_local! {
    // CURRENT spans the outer transaction. OWNER spans just the branch that
    // opened a savepoint. Identity also distinguishes two visits to one depth.
    static CURRENT: RefCell<Option<Arc<usize>>>;
    static OWNER: Arc<usize>;
}

pub(super) async fn scope<T>(work: impl Future<Output = T>) -> T {
    CURRENT.scope(RefCell::new(None), work).await
}

pub(super) fn check_access() -> Result<(), String> {
    let matches = CURRENT
        .try_with(|current| match current.borrow().as_ref() {
            None => OWNER.try_with(|_| ()).is_err(),
            Some(active) => OWNER
                .try_with(|owner| Arc::ptr_eq(active, owner))
                .unwrap_or(false),
        })
        .unwrap_or_else(|_| OWNER.try_with(|_| ()).is_err());
    if matches {
        Ok(())
    } else {
        Err("another branch owns this savepoint or the transaction must roll back".into())
    }
}

pub(in crate::facade) fn level() -> usize {
    if !in_transaction() {
        return 0;
    }
    OWNER.try_with(|n| **n).unwrap_or(1)
}

fn control(sql: String) -> Result<(), String> {
    let mysql = with_transaction(|txn| match &mut *txn.borrow_mut() {
        #[cfg(feature = "mysql")]
        TxnState::MySql(session) => Some(session.savepoint_statement(sql.clone())),
        TxnState::None => Some(Err("missing savepoint connection".into())),
        _ => None,
    });
    mysql.unwrap_or_else(|| statement_operation(&sql).map(|_| ()))
}

struct Guard {
    token: Arc<usize>,
    parent: Option<Arc<usize>>,
    callback_mark: usize,
    done: bool,
}

impl Guard {
    fn open() -> Result<Self, String> {
        check_access()?;
        if CURRENT.try_with(|_| ()).is_err() || !in_transaction() {
            return Err("DB::savepoint requires a scoped DB::transaction".into());
        }
        let depth = level() + 1;
        let sql = if is_sqlserver() {
            format!("SAVE TRANSACTION rf_sp_{depth}")
        } else {
            format!("SAVEPOINT rf_sp_{depth}")
        };
        control(sql)?;
        let token = Arc::new(depth);
        let parent = CURRENT.with(|current| current.replace(Some(token.clone())));
        Ok(Self {
            token,
            parent,
            callback_mark: ASYNC_TXN.with(|slot| slot.after_commit.borrow().len()),
            done: false,
        })
    }

    fn finish(&mut self, release: bool) -> Result<(), String> {
        // If cleanup fails, keep the child token in CURRENT. No parent query
        // or COMMIT is allowed until the outer transaction rolls back.
        self.done = true;
        let owns = CURRENT
            .try_with(|current| {
                current
                    .borrow()
                    .as_ref()
                    .is_some_and(|n| Arc::ptr_eq(n, &self.token))
            })
            .unwrap_or(false);
        if !owns || !in_transaction() {
            return Err("savepoint lost its owning transaction".into());
        }
        let name = format!("rf_sp_{}", self.token);
        if !release {
            let sql = if is_sqlserver() {
                format!("ROLLBACK TRANSACTION {name}")
            } else {
                format!("ROLLBACK TO SAVEPOINT {name}")
            };
            control(sql)?;
            // Include callbacks registered by successfully released children.
            // Drop captured values outside the RefCell borrow.
            let discarded =
                ASYNC_TXN.with(|slot| slot.after_commit.borrow_mut().split_off(self.callback_mark));
            drop(discarded);
        }
        if !is_sqlserver() {
            control(format!("RELEASE SAVEPOINT {name}"))?;
        }
        CURRENT.with(|current| current.replace(self.parent.take()));
        Ok(())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.finish(false);
        }
    }
}

pub(in crate::facade) async fn run<T, F, E>(work: impl FnOnce() -> F) -> Result<T, E>
where
    E: From<String>,
    F: Future<Output = Result<T, E>>,
{
    let mut guard = Guard::open()?;
    let token = guard.token.clone();
    // Only released writes count towards sticky reads on the parent.
    super::super::named::on_commit(OWNER.scope(token, async move {
        let result = work().await;
        guard.finish(result.is_ok())?;
        result
    }))
    .await
}
