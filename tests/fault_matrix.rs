use std::cell::Cell;
use std::rc::Rc;

use krylite::{
    Config, Database, Error, MemoryStorage, Region, Statement, Storage, StorageError, Value,
};

const IO_FAULT: StorageError = StorageError(911);

#[derive(Clone, Copy)]
enum Mode {
    Once,
    Persistent,
}

struct Failure {
    position: usize,
    mode: Mode,
    calls: Cell<usize>,
}

impl Failure {
    fn new(position: usize, mode: Mode) -> Rc<Self> {
        Rc::new(Self {
            position,
            mode,
            calls: Cell::new(0),
        })
    }

    fn operation(&self) -> Result<(), StorageError> {
        let call = self.calls.get() + 1;
        self.calls.set(call);
        if call == self.position || (call > self.position && matches!(self.mode, Mode::Persistent))
        {
            Err(IO_FAULT)
        } else {
            Ok(())
        }
    }
}

struct Disk {
    volatile: MemoryStorage,
    durable: MemoryStorage,
    failure: Rc<Failure>,
}

impl Disk {
    fn new(durable: MemoryStorage, failure: Rc<Failure>) -> Self {
        Self {
            volatile: durable.clone(),
            durable,
            failure,
        }
    }
}

impl Storage for Disk {
    fn len(&mut self, region: Region) -> Result<u64, StorageError> {
        self.failure.operation()?;
        self.volatile.len(region)
    }

    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), StorageError> {
        self.failure.operation()?;
        self.volatile.read_exact(region, offset, bytes)
    }

    fn write_all(&mut self, region: Region, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.failure.operation()?;
        self.volatile.write_all(region, offset, bytes)
    }

    fn truncate(&mut self, region: Region, len: u64) -> Result<(), StorageError> {
        self.failure.operation()?;
        self.volatile.truncate(region, len)
    }

    fn sync(&mut self, region: Region) -> Result<(), StorageError> {
        self.failure.operation()?;
        let size = self.volatile.len(region)?;
        let mut bytes = vec![0; size as usize];
        self.volatile.read_exact(region, 0, &mut bytes)?;
        self.durable.truncate(region, size)?;
        self.durable.write_all(region, 0, &bytes)
    }

    fn publish_checkpoint(&mut self) -> Result<(), StorageError> {
        self.failure.operation()?;
        assert_eq!(
            self.volatile.len(Region::Staging)?,
            self.durable.len(Region::Staging)?
        );
        self.durable.publish_checkpoint()?;
        self.volatile.publish_checkpoint()
    }
}

fn add(db: &mut Database<impl Storage>) -> krylite::Result<()> {
    let mut tx = db.begin();
    tx.insert("t", vec![Value::Integer(2), Value::Blob(vec![55; 1500])])?;
    db.commit(tx)?;
    Ok(())
}

#[test]
fn indexed_io_faults_cover_commit_checkpoint_and_compound_recovery() {
    let config = Config {
        checkpoint_buffer_bytes: 256,
        ..Config::default()
    };
    let mut baseline = Database::open(MemoryStorage::default(), config).unwrap();
    let mut tx = baseline.begin();
    Statement::prepare("CREATE TABLE t (id INTEGER PRIMARY KEY, payload BLOB)")
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    baseline.commit(tx).unwrap();
    baseline.checkpoint().unwrap();
    let previous = baseline.snapshot().integrity_root();
    let baseline = baseline.into_storage();
    let mut expected = Database::open(baseline.clone(), config).unwrap();
    add(&mut expected).unwrap();
    let committed = expected.snapshot().integrity_root();

    let meter = Failure::new(usize::MAX, Mode::Once);
    let mut db = Database::open(Disk::new(baseline.clone(), meter.clone()), config).unwrap();
    let open_operations = meter.calls.get();
    add(&mut db).unwrap();
    db.checkpoint().unwrap();
    let operations = meter.calls.get() - open_operations;
    assert!(operations >= 10);

    let mut recovery_faults = 0;
    for mode in [Mode::Once, Mode::Persistent] {
        for position in 1..=operations {
            let fault = Failure::new(open_operations + position, mode);
            let mut db = Database::open(Disk::new(baseline.clone(), fault), config).unwrap();
            let result = add(&mut db).and_then(|()| db.checkpoint());
            assert!(matches!(
                result,
                Err(Error::Storage(IO_FAULT) | Error::Indeterminate(IO_FAULT))
            ));
            let crashed = db.into_storage().durable;
            let reference = Database::open(crashed.clone(), config).unwrap();
            let root = reference.snapshot().integrity_root();
            assert!(root == previous || root == committed);
            let meter = Failure::new(usize::MAX, mode);
            Database::open(Disk::new(crashed.clone(), meter.clone()), config).unwrap();
            for recovery_call in 1..=meter.calls.get() {
                recovery_faults += 1;
                let failed_disk = Disk::new(crashed.clone(), Failure::new(recovery_call, mode));
                assert!(matches!(
                    Database::open(failed_disk, config),
                    Err(Error::Storage(IO_FAULT))
                ));
                let reopened = Database::open(crashed.clone(), config).unwrap();
                assert_eq!(reopened.snapshot().integrity_root(), root);
            }
        }
    }
    println!(
        "native_io_faults={},compound_recovery_faults={recovery_faults}",
        2 * operations
    );
}
