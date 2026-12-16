//! Snapshot isolation with immutable disk page generations. Writers modify a
//! private B+ tree, then certify exact primary keys under the publication lock.
use super::{Catalog, Database, QueryResult};
use crate::btree::BPlusTree;
use crate::storage::{BufferPool, Snapshot};
use anyhow::{anyhow, bail, ensure, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

type Key = (String, i64);

struct Generation {
    pages: Snapshot,
    catalog: Catalog,
    capacity: usize,
    work_mem: usize,
    order: usize,
}

//A transaction ID describes ownership. The commit sequence describes
//visibility, since two writers may publish in reverse allocation order.
struct Expiry {
    xmin: Option<u64>,
    xmax: u64,
    end: u64,
}
#[derive(Default)]
struct Registry {
    head: Option<Arc<Generation>>,
    current: u64,
    next: u64,
    schema: u64,
    active: BTreeMap<u64, u64>,
    history: BTreeMap<Key, Vec<Expiry>>,
    conflicts: u64,
    faulted: bool,
}

impl Registry {
    fn oldest(&self) -> u64 {
        self.active.values().copied().min().unwrap_or(self.current)
    }
    fn release(&mut self, id: u64) {
        let before = self.oldest();
        self.active.remove(&id);
        let oldest = self.oldest();
        if before != oldest || self.active.is_empty() {
            self.history.retain(|_, chain| {
                chain.retain(|v| v.end > oldest);
                !chain.is_empty()
            });
        }
    }
    fn conflict(&self, w: &Workspace) -> bool {
        self.schema > w.start
            || (w.ddl && self.current != w.start)
            || w.writes.keys().any(|key| {
                self.history
                    .get(key)
                    .and_then(|c| c.last())
                    .is_some_and(|e| e.end > w.start)
            })
    }
}

fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    m.lock()
        .map_err(|_| anyhow!("database unavailable after thread failure"))
}

#[derive(Clone)]
pub struct Engine {
    db: Arc<Mutex<Database>>,
    state: Arc<Mutex<Registry>>,
}
pub struct Session {
    db: Database,
}

pub(super) struct Workspace {
    pub engine: Engine,
    pub id: u64,
    start: u64,
    pub ddl: bool,
    writes: BTreeMap<Key, Option<u64>>,
}

impl Workspace {
    pub fn mark(&mut self, table: &str, key: i64, old: Option<u64>) {
        self.writes
            .entry((table.to_ascii_lowercase(), key))
            .or_insert(old);
    }
    fn release(&mut self) {
        if self.id != 0 {
            if let Ok(mut state) = self.engine.state.lock() {
                state.release(self.id);
            }
            self.id = 0;
        }
        self.ddl = false;
        self.writes.clear();
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        self.release();
    }
}

impl Engine {
    ///Create one coordinator per database. Once shared, route writes through sessions.
    pub fn new(db: Arc<Mutex<Database>>) -> Self {
        Self {
            db,
            state: Arc::default(),
        }
    }

    pub fn database(&self) -> Arc<Mutex<Database>> {
        self.db.clone()
    }

    fn head(&self) -> Result<Arc<Generation>> {
        if let Some(head) = &lock(&self.state)?.head {
            return Ok(head.clone());
        }
        let mut db = lock(&self.db)?;
        let mut state = lock(&self.state)?;
        ensure!(!db.in_transaction(), "database has a private transaction");
        if state.head.is_none() {
            let head = Generation {
                pages: db.pool.snapshot(None)?,
                catalog: db.catalog.clone(),
                capacity: db.pool.stats().capacity,
                work_mem: db.work_mem,
                order: db.order,
            };
            state.next = db.catalog.1;
            state.current = db.catalog.1;
            state.head = Some(Arc::new(head));
        }
        Ok(state.head.as_ref().unwrap().clone())
    }
    pub fn session(&self) -> Result<Session> {
        let head = self.head()?;
        let mut pool = BufferPool::branch(&head.pages, head.capacity)?;
        pool.detach();
        Ok(Session {
            db: Database {
                pool,
                catalog: head.catalog.clone(),
                transaction_catalog: None,
                catalog_dirty: false,
                order: head.order,
                writer: 0,
                work_mem: head.work_mem,
                branch: Some(Workspace {
                    engine: self.clone(),
                    id: 0,
                    start: 0,
                    ddl: false,
                    writes: BTreeMap::new(),
                }),
            },
        })
    }
    pub fn status(&self) -> Value {
        let Ok(s) = self.state.lock() else {
            return json!({"faulted":true});
        };
        let active: Vec<_> = s
            .active
            .iter()
            .map(|(id, start)| json!({"tx_id":id,"snapshot":start}))
            .collect();
        let retained = s.history.values().map(Vec::len).sum::<usize>();
        let recent = s
            .history
            .values()
            .filter_map(|chain| chain.last())
            .take(16)
            .map(|e| json!({"xmin":e.xmin,"xmax":e.xmax,"commit":e.end}))
            .collect::<Vec<_>>();
        json!({"current":s.current,"oldest":s.oldest(),"active":active,"retained_versions":retained,
            "conflicts":s.conflicts,"intervals":recent,"faulted":s.faulted})
    }

    pub fn checkpoint(&self) -> Result<()> {
        let mut master = lock(&self.db)?;
        let result = master.checkpoint();
        let mut state = lock(&self.state)?;
        state.faulted = master.pool.is_faulted();
        result?;
        if let Some(head) = &mut state.head {
            let old = head.as_ref();
            let mut pages = old.pages.clone();
            pages.refresh(&master.pool);
            *head = Arc::new(Generation {
                pages,
                catalog: old.catalog.clone(),
                capacity: old.capacity,
                work_mem: old.work_mem,
                order: old.order,
            });
        }
        Ok(())
    }
}

impl Session {
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        self.with(|db| db.execute(sql))
    }
    pub fn execute_batch(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        self.with(|db| db.execute_batch(sql))
    }
    pub fn in_transaction(&self) -> bool {
        self.db.in_transaction()
    }
    pub fn snapshot(&self) -> Option<u64> {
        self.db
            .branch
            .as_ref()
            .filter(|b| b.id != 0)
            .map(|b| b.start)
    }
    pub fn tx_id(&self) -> Option<u64> {
        self.db.branch.as_ref().filter(|b| b.id != 0).map(|b| b.id)
    }
    ///Run an operation without holding a lock on any other session.
    pub fn with<T>(&mut self, f: impl FnOnce(&mut Database) -> Result<T>) -> Result<T> {
        self.db.renew()?;
        let result = f(&mut self.db);
        if !self.db.in_transaction() {
            self.db.end_view();
        }
        result
    }
}

impl Database {
    pub(super) fn renew(&mut self) -> Result<()> {
        let Some(ws) = self.branch.as_mut() else {
            return Ok(());
        };
        if ws.id != 0 {
            return Ok(());
        }
        let head = {
            let mut state = lock(&ws.engine.state)?;
            ensure!(!state.faulted, "database faulted, reopen to recover");
            state.next = state
                .next
                .checked_add(1)
                .ok_or_else(|| anyhow!("transaction IDs exhausted"))?;
            ws.id = state.next;
            ws.start = state.current;
            state.active.insert(ws.id, ws.start);
            state.head.as_ref().unwrap().clone()
        };
        if let Err(e) = self.pool.rebase(&head.pages) {
            ws.release();
            return Err(e);
        }
        self.catalog = head.catalog.clone();
        Ok(())
    }

    pub(super) fn end_view(&mut self) {
        if let Some(ws) = &mut self.branch {
            ws.release();
            self.pool.detach();
        }
    }

    pub(super) fn publish_branch(&mut self) -> Result<()> {
        if self.catalog_dirty {
            let ws = self.branch.as_ref().unwrap();
            let engine = ws.engine.clone();
            let mut master = lock(&engine.db)?;
            let (head, seq) = {
                let mut state = lock(&engine.state)?;
                ensure!(
                    !state.faulted && !master.pool.is_faulted(),
                    "database faulted"
                );
                if state.conflict(ws) {
                    state.conflicts += 1;
                    bail!("write conflict with a newer commit, restart transaction");
                }
                (state.head.as_ref().unwrap().clone(), state.current + 1)
            };
            //The state lock is never held across B+ tree work or WAL sync.
            //New readers may still pin the previous immutable generation.
            let result = master.guarded(|db| {
                db.begin()?;
                if ws.start == seq - 1 {
                    db.pool.install_branch(&mut self.pool)?;
                    db.catalog = self.catalog.clone();
                } else {
                    merge(db, &self.catalog, &mut self.pool, ws)?;
                    db.validate_constraints()?;
                }
                db.catalog.1 = db.catalog.1.max(ws.id);
                db.pool.save_catalog(&db.catalog.bytes()?)?;
                let mut pages = db.pool.snapshot(Some(&head.pages))?;
                db.commit()?;
                pages.refresh(&db.pool);
                Ok(pages)
            });
            let mut state = lock(&engine.state)?;
            state.faulted = master.pool.is_faulted();
            let pages = result?;
            state.current = seq;
            if ws.ddl {
                state.schema = seq;
            }
            for (key, &xmin) in &ws.writes {
                state.history.entry(key.clone()).or_default().push(Expiry {
                    xmin,
                    xmax: ws.id,
                    end: seq,
                });
            }
            state.head = Some(Arc::new(Generation {
                pages,
                catalog: master.catalog.clone(),
                capacity: head.capacity,
                work_mem: head.work_mem,
                order: head.order,
            }));
        }
        self.rollback()
    }
}

//Apply only the final images of touched keys to the latest trees. Replaying
//the original predicates here would also update concurrent phantom inserts.
fn merge(
    master: &mut Database,
    source: &Catalog,
    pool: &mut BufferPool,
    ws: &Workspace,
) -> Result<()> {
    for (name, key) in ws.writes.keys() {
        let table = master.catalog.get_mut(name)?;
        let mut tree = BPlusTree::open(table.root, table.order);
        if let Some(previous) = tree.get(&mut master.pool, *key)? {
            let old = table.decode(*key, &previous)?;
            table.maintain(&mut master.pool, Some(&old), None)?;
            ensure!(
                tree.delete(&mut master.pool, *key)?,
                "missing certified key"
            );
            table.rows -= 1;
        }
        table.root = tree.root;
    }
    for (name, key) in ws.writes.keys() {
        let src = source.get(name)?;
        let image = BPlusTree::open(src.root, src.order).get(pool, *key)?;
        let table = master.catalog.get_mut(name)?;
        let mut tree = BPlusTree::open(table.root, table.order);
        if let Some(bytes) = image {
            let row = table.decode(*key, &bytes)?;
            tree.insert(&mut master.pool, *key, bytes)?;
            table.maintain(&mut master.pool, None, Some(&row))?;
            table.rows += 1;
        }
        table.root = tree.root;
    }
    Ok(())
}

impl Engine {
    pub(super) fn vacuum(&self) -> Result<QueryResult> {
        let mut db = lock(&self.db)?;
        let outcome = db.guarded(Database::rebuild);
        let mut state = lock(&self.state)?;
        state.faulted = db.pool.is_faulted();
        let (result, pages) = outcome?;
        state.current += 1;
        state.schema = state.current;
        state.next = state.next.max(state.current);
        state.head = Some(Arc::new(Generation {
            pages,
            catalog: db.catalog.clone(),
            order: db.order,
            capacity: db.pool.stats().capacity,
            work_mem: db.work_mem,
        }));
        Ok(result)
    }
}
