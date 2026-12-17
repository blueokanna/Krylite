use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use krylite::{
    Config, Database, Error, Output, Region, Statement, Storage, StorageError, Transaction, Value,
};

use super::{INVALID_HANDLE, LIMIT, OUT_OF_MEMORY, POISONED, Result, TRANSACTION_STATE};

pub struct HostStorage(pub Box<dyn Storage + Send>);

impl Storage for HostStorage {
    fn len(&mut self, region: Region) -> std::result::Result<u64, StorageError> {
        self.0.len(region)
    }

    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        buffer: &mut [u8],
    ) -> std::result::Result<(), StorageError> {
        self.0.read_exact(region, offset, buffer)
    }

    fn write_all(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &[u8],
    ) -> std::result::Result<(), StorageError> {
        self.0.write_all(region, offset, bytes)
    }

    fn truncate(&mut self, region: Region, len: u64) -> std::result::Result<(), StorageError> {
        self.0.truncate(region, len)
    }

    fn sync(&mut self, region: Region) -> std::result::Result<(), StorageError> {
        self.0.sync(region)
    }

    fn publish_checkpoint(&mut self) -> std::result::Result<(), StorageError> {
        self.0.publish_checkpoint()
    }
}

pub struct Connection {
    db: Database<HostStorage>,
    tx: Option<Transaction>,
    needs_reopen: bool,
}

type SharedConnection = Arc<Mutex<Option<Connection>>>;

enum Object {
    Connection(SharedConnection),
    Statement(Arc<Statement>),
    PendingResult,
    Result(Output),
}

struct Registry {
    next_id: u64,
    objects: HashMap<u64, Object>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| {
    Mutex::new(Registry {
        next_id: 1,
        objects: HashMap::new(),
    })
});

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|error| error.into_inner())
}

fn register(object: Object) -> Result<u64> {
    let mut registry = registry();
    let id = registry.next_id;
    let next = id.checked_add(1).ok_or(LIMIT)?;
    registry.objects.try_reserve(1).map_err(|_| OUT_OF_MEMORY)?;
    registry.next_id = next;
    registry.objects.insert(id, object);
    Ok(id)
}

fn remove(id: u64, matches: impl FnOnce(&Object) -> bool) -> Result<Object> {
    let mut registry = registry();
    if registry.objects.get(&id).is_some_and(matches) {
        return registry.objects.remove(&id).ok_or(INVALID_HANDLE);
    }
    Err(INVALID_HANDLE)
}

impl Connection {
    pub fn open(storage: impl Storage + Send + 'static) -> Result<u64> {
        let db = Database::open(HostStorage(Box::new(storage)), Config::default())
            .map_err(super::engine_error)?;
        register(Object::Connection(Arc::new(Mutex::new(Some(Self {
            db,
            tx: None,
            needs_reopen: false,
        })))))
    }

    pub fn with<T>(id: u64, run: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let shared = match registry().objects.get(&id) {
            Some(Object::Connection(state)) => Arc::clone(state),
            _ => return Err(INVALID_HANDLE),
        };
        let mut state = shared.lock().map_err(|_| POISONED)?;
        let connection = state.as_mut().ok_or(INVALID_HANDLE)?;
        if connection.needs_reopen {
            return Err(POISONED);
        }
        run(connection)
    }

    pub fn close(id: u64) -> Result<()> {
        let Object::Connection(shared) =
            remove(id, |object| matches!(object, Object::Connection(_)))?
        else {
            unreachable!("connection kind checked on removal")
        };
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        drop(state.take());
        Ok(())
    }

    pub fn begin(&mut self) -> Result<()> {
        if self.tx.is_some() {
            return Err(TRANSACTION_STATE);
        }
        self.tx = Some(self.db.begin());
        Ok(())
    }

    pub fn commit(&mut self) -> Result<u64> {
        let tx = self.tx.take().ok_or(TRANSACTION_STATE)?;
        self.commit_transaction(tx)
    }

    fn commit_transaction(&mut self, tx: Transaction) -> Result<u64> {
        self.db
            .commit(tx)
            .map(|commit| commit.sequence)
            .map_err(|error| {
                self.needs_reopen = matches!(error, Error::Indeterminate(_) | Error::Poisoned);
                super::engine_error(error)
            })
    }

    pub fn rollback(&mut self) -> Result<()> {
        self.tx.take().ok_or(TRANSACTION_STATE)?;
        Ok(())
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        if self.tx.is_some() {
            return Err(TRANSACTION_STATE);
        }
        self.db.checkpoint().map_err(|error| {
            self.needs_reopen = matches!(error, Error::Storage(_) | Error::Poisoned);
            super::engine_error(error)
        })
    }

    pub fn execute(&mut self, statement: &Statement, parameters: &[Value]) -> Result<Output> {
        if let Some(tx) = self.tx.as_mut() {
            return statement
                .execute(tx, parameters)
                .map_err(super::engine_error);
        }
        let mut tx = self.db.begin();
        let result = statement
            .execute(&mut tx, parameters)
            .map_err(super::engine_error)?;
        if matches!(result, Output::Changed(_)) {
            self.commit_transaction(tx)?;
        }
        Ok(result)
    }
}

pub fn prepare(sql: &str) -> Result<u64> {
    let statement = Statement::prepare(sql).map_err(super::engine_error)?;
    register(Object::Statement(Arc::new(statement)))
}

pub fn statement(id: u64) -> Result<Arc<Statement>> {
    match registry().objects.get(&id) {
        Some(Object::Statement(statement)) => Ok(Arc::clone(statement)),
        _ => Err(INVALID_HANDLE),
    }
}

pub fn release_statement(id: u64) -> Result<()> {
    remove(id, |object| matches!(object, Object::Statement(_)))?;
    Ok(())
}

// Reserve a result slot before an autocommit write can become visible.
pub struct PendingResult(u64);

impl PendingResult {
    pub fn reserve() -> Result<Self> {
        register(Object::PendingResult).map(Self)
    }

    pub fn publish(mut self, output: Output) -> u64 {
        let id = self.0;
        let mut registry = registry();
        let slot = registry
            .objects
            .get_mut(&id)
            .expect("pending result reserved");
        *slot = Object::Result(output);
        self.0 = 0;
        id
    }
}

impl Drop for PendingResult {
    fn drop(&mut self) {
        if self.0 != 0 {
            registry().objects.remove(&self.0);
        }
    }
}

pub fn result<T>(id: u64, read: impl FnOnce(&Output) -> Result<T>) -> Result<T> {
    match registry().objects.get(&id) {
        Some(Object::Result(result)) => read(result),
        _ => Err(INVALID_HANDLE),
    }
}

pub fn release_result(id: u64) -> Result<()> {
    remove(id, |object| matches!(object, Object::Result(_)))?;
    Ok(())
}
