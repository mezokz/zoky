use super::*;
use std::{
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize, Serialize)]
pub struct Record {
    pub started: u64,
    pub finished: Option<u64>,
    pub command: Option<String>,
    pub status: String,
    pub blocks: Vec<Block>,
    pub error: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Block {
    pub command: String,
    pub block: u32,
    pub action: String,
    pub status: String,
    pub outputs: Vec<String>,
    #[serde(default)]
    pub results: Values,
    pub error: Option<String>,
}

pub struct Entry {
    path: PathBuf,
    lock: fs::File,
    pub record: Record,
}

pub fn safe_results(action: &str, values: &Values) -> Values {
    let candidate = match action {
        "program" | "script" => values
            .get("code")
            .filter(|v| v.as_str() == "0")
            .map(|v| ("code", v)),
        "http" => values
            .get("status")
            .filter(|v| {
                v.parse::<u16>()
                    .is_ok_and(|status| (100..=599).contains(&status))
            })
            .map(|v| ("status", v)),
        "battery" => values
            .get("level")
            .filter(|v| v.parse::<u8>().is_ok_and(|level| level <= 100))
            .map(|v| ("level", v)),
        _ => None,
    };
    candidate
        .into_iter()
        .map(|(key, value)| (key.into(), value.clone()))
        .collect()
}

pub fn diagnostic(live: &str) -> &'static str {
    if live.starts_with("Ошибка ввода-вывода.") || live.starts_with("Нет доступа к ")
    {
        "Ошибка доступа или ввода-вывода."
    } else if live.starts_with("Не найдено ")
        || live.starts_with("Установите ")
        || live.starts_with("Нужен сеанс ")
    {
        "Не найдены системная зависимость или указанный объект."
    } else if live.starts_with("Программа завершилась ") || live.starts_with("Скрипт завершился ")
    {
        "Внешний процесс вернул ошибку."
    } else if live.starts_with("Укажите ") || live.starts_with("Проверьте ") {
        "Не прошла проверка параметров или среды."
    } else {
        "Действие завершилось ошибкой."
    }
}

pub fn now() -> u64 {
    clock().as_millis() as u64
}

fn clock() -> std::time::Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

impl Entry {
    pub fn start(root: &Path) -> std::io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        let time = clock();
        let base = format!("{:032}-{}", time.as_nanos(), std::process::id());
        let mut serial = 0;
        let (path, lock) = loop {
            let path = root.join(format!("{base}-{serial}.json"));
            let lock = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path.with_extension("lock"));
            match lock {
                Ok(lock) => break (path, lock),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => serial += 1,
                Err(e) => return Err(e),
            }
        };
        lock.lock()?;
        let entry = Self {
            path,
            lock,
            record: Record {
                started: time.as_millis() as u64,
                finished: None,
                command: None,
                status: "running".into(),
                blocks: Vec::new(),
                error: None,
            },
        };
        entry.persist()?;
        Ok(entry)
    }

    pub fn persist(&self) -> std::io::Result<()> {
        let temp = self.path.with_extension("tmp");
        let write = || -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(&serde_json::to_vec(&self.record)?)?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)?;
            fs::File::open(self.path.parent().unwrap())?.sync_all()
        };
        let result = write();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

pub fn read(root: &Path) -> std::io::Result<Vec<Record>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut files = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.retain(|p| p.extension().is_some_and(|e| e == "json"));
    files.sort_unstable_by(|a, b| b.cmp(a));
    files
        .into_iter()
        .take(100)
        .map(|p| {
            let lock = fs::OpenOptions::new()
                .write(true)
                .open(p.with_extension("lock"))?;
            let taken = match lock.try_lock() {
                Ok(()) => true,
                Err(std::fs::TryLockError::WouldBlock) => false,
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            };
            let mut record: Record = serde_json::from_slice(&fs::read(&p)?)?;
            if taken && record.status == "running" {
                record.status = "interrupted".into();
                record.error = Some("Приложение завершилось во время запуска.".into());
            }
            Ok(record)
        })
        .collect()
}
