use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    pub trigger_block_ids: Vec<u32>,
    #[serde(default)]
    pub names: HashMap<u32, String>,
    pub blocks: Vec<Block>,
    pub connections: Vec<Connection>,
}

#[derive(Deserialize)]
struct LegacyScenario {
    name: String,
    trigger_block_id: Option<u32>,
    blocks: Vec<Block>,
    connections: Vec<Connection>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub id: u32,
    pub text: String,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub from: u32,
    pub to: u32,
}

impl Scenario {
    pub fn matching_trigger(&self, phrase: &str) -> Option<&Block> {
        self.blocks.iter().find(|block| {
            self.trigger_block_ids.contains(&block.id) && normalize_trigger(&block.text) == phrase
        })
    }

    pub fn workflows(&self) -> Result<HashMap<u32, Vec<String>>, String> {
        if self
            .blocks
            .iter()
            .any(|block| normalize_trigger(&block.text).is_empty())
        {
            return Err("Заполните текст каждого блока.".to_owned());
        }
        let mut blocks = HashMap::new();
        for block in &self.blocks {
            if !block.x.is_finite() || !block.y.is_finite() {
                return Err("Некорректная позиция блока.".to_owned());
            }
            if blocks.insert(block.id, block).is_some() {
                return Err("В сценарии есть повторяющиеся блоки.".to_owned());
            }
        }

        let mut triggers = HashSet::new();
        let mut phrases = HashSet::new();
        for &id in &self.trigger_block_ids {
            let block = blocks.get(&id).ok_or("Блок запуска не найден.")?;
            if !triggers.insert(id) || !phrases.insert(normalize_trigger(&block.text)) {
                return Err("Такая фраза запуска уже существует.".to_owned());
            }
        }

        let mut outgoing: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut edges = HashSet::new();
        for connection in &self.connections {
            if !blocks.contains_key(&connection.from) || !blocks.contains_key(&connection.to) {
                return Err("Связь указывает на отсутствующий блок.".to_owned());
            }
            if triggers.contains(&connection.to) {
                return Err("Связь не может вести к фразе запуска.".to_owned());
            }
            if !edges.insert((connection.from, connection.to)) {
                return Err("В сценарии есть повторяющиеся связи.".to_owned());
            }
            outgoing
                .entry(connection.from)
                .or_default()
                .push(connection.to);
        }

        let mut workflows = HashMap::new();
        let mut owners = HashSet::new();
        for &trigger in &self.trigger_block_ids {
            let ordered = visit(trigger, &outgoing)?;
            if ordered.len() < 2 {
                return Err(format!(
                    "Добавьте действие для «{}».",
                    blocks[&trigger].text
                ));
            }
            if ordered.iter().any(|&id| !owners.insert(id)) {
                return Err("Связь объединяет независимые группы.".to_owned());
            }
            let actions = ordered
                .into_iter()
                .rev()
                .skip(1)
                .map(|id| blocks[&id].text.trim().to_owned())
                .collect();
            workflows.insert(trigger, actions);
        }
        if owners.len() != blocks.len() {
            return Err("Свяжите каждый блок действия с блоком запуска.".to_owned());
        }
        Ok(workflows)
    }
}

// Обратный обход сохраняет порядок ветвей и ставит общий блок после предшественников.
pub(crate) fn visit(trigger: u32, outgoing: &HashMap<u32, Vec<u32>>) -> Result<Vec<u32>, String> {
    let mut active = HashSet::new();
    let mut done = HashSet::new();
    let mut ordered = Vec::new();
    let mut stack = vec![(trigger, false)];
    while let Some((id, exit)) = stack.pop() {
        if exit {
            active.remove(&id);
            done.insert(id);
            ordered.push(id);
        } else if !done.contains(&id) {
            if !active.insert(id) {
                return Err("Связи команды образуют цикл.".to_owned());
            }
            stack.push((id, true));
            if let Some(children) = outgoing.get(&id) {
                stack.extend(children.iter().map(|&child| (child, false)));
            }
        }
    }
    Ok(ordered)
}

pub fn normalize_trigger(text: &str) -> String {
    text.trim()
        .trim_end_matches(['.', '!', '?', '…'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('ё', "е")
}

pub fn storage_path() -> Result<PathBuf, String> {
    let dirs = BaseDirs::new().ok_or("Не найдена папка настроек ZOKY.")?;
    Ok(dirs.config_dir().join("zoky").join("scenarios.json"))
}

pub fn load(path: &Path) -> Result<Scenario, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Scenario::default()),
        Err(error) => return Err(format!("Не удалось прочитать сценарии: {error}")),
    };
    let parse_error = |error| format!("Не удалось разобрать файл сценариев: {error}");
    if raw.trim_start().starts_with('[') {
        migrate(serde_json::from_str(&raw).map_err(parse_error)?)
    } else {
        serde_json::from_str(&raw).map_err(parse_error)
    }
}

fn migrate(groups: Vec<LegacyScenario>) -> Result<Scenario, String> {
    let mut canvas = Scenario::default();
    let mut next_id = 0_u32;
    let mut bottom: Option<f64> = None;
    for group in groups {
        let Some(first) = group.blocks.first() else {
            continue;
        };
        let trigger = group.trigger_block_id.unwrap_or(first.id);
        let top = group
            .blocks
            .iter()
            .map(|block| block.y)
            .fold(f64::INFINITY, f64::min);
        let offset = bottom.map_or(0.0, |bottom| (bottom + 112.0 - top).max(0.0));
        let mut ids = HashMap::new();
        for mut block in group.blocks {
            next_id = next_id.checked_add(1).ok_or("Слишком много блоков.")?;
            ids.insert(block.id, next_id);
            block.id = next_id;
            block.y += offset;
            bottom = Some(bottom.map_or(block.y, |value| value.max(block.y)));
            canvas.blocks.push(block);
        }
        let mapped = |id| {
            ids.get(&id)
                .copied()
                .ok_or("Блок сохранённого сценария не найден.")
        };
        let trigger = mapped(trigger)?;
        canvas.trigger_block_ids.push(trigger);
        canvas.names.insert(trigger, group.name);
        for edge in group.connections {
            canvas.connections.push(Connection {
                from: mapped(edge.from)?,
                to: mapped(edge.to)?,
            });
        }
    }
    Ok(canvas)
}

#[cfg(test)]
pub fn save(path: &Path, mut scenario: Scenario) -> Result<Scenario, String> {
    scenario.workflows()?;
    for block in &mut scenario.blocks {
        block.text = block.text.trim().to_owned();
    }

    let directory = path
        .parent()
        .ok_or("Не найдена папка для сохранения сценариев.")?;
    let _lock = (|| {
        fs::create_dir_all(directory)?;
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        file.lock()?;
        Ok::<_, std::io::Error>(file)
    })()
    .map_err(|error| format!("Не удалось открыть хранилище сценариев: {error}"))?;
    let raw = serde_json::to_vec_pretty(&scenario)
        .map_err(|error| format!("Не удалось подготовить сценарии к сохранению: {error}"))?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = fs::write(&temporary, raw).and_then(|()| fs::rename(&temporary, path));
    if let Err(error) = result {
        let _ = fs::remove_file(temporary);
        return Err(format!("Не удалось сохранить сценарий: {error}"));
    }
    Ok(scenario)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn migrates_independent_groups_and_rejects_cross_group_edges_cycles_and_duplicates() {
        let dir = crate::tests::scratch_dir();
        let path = dir.join("scenarios.json");
        let block = |id, text| json!({"id": id, "text": text, "x": 20, "y": 30});
        let edge = |from, to| json!({"from": from, "to": to});
        let legacy = json!([
            {"name":"Игры", "blocks":[block(1,"Игры"),block(2,"Открой Discord"),block(3,"Открой Steam")],
             "connections":[edge(1,2),edge(2,3)]},
            {"name":"Музыка", "trigger_block_id":2, "blocks":[block(1,"Открой плеер"),block(2,"Музыка")],
             "connections":[edge(2,1)]}
        ]);
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut canvas = load(&path).unwrap();
        assert_eq!(canvas.blocks.len(), 5);
        assert_eq!(canvas.trigger_block_ids, [1, 5]);
        assert_eq!(canvas.names[&5], "Музыка");
        assert_eq!(canvas.blocks[0].y, 30.0);
        assert_eq!(canvas.blocks[3].y, canvas.blocks[4].y);
        let workflows = canvas.workflows().unwrap();
        assert_eq!(workflows[&1], ["Открой Discord", "Открой Steam"]);
        assert_eq!(workflows[&5], ["Открой плеер"]);
        assert_eq!(save(&path, canvas.clone()).unwrap(), load(&path).unwrap());
        canvas.connections.push(Connection { from: 5, to: 2 });
        assert!(canvas.workflows().unwrap_err().contains("независимые"));
        canvas.connections.pop();
        canvas.connections.push(Connection { from: 3, to: 2 });
        assert!(canvas.workflows().unwrap_err().contains("цикл"));
        canvas.connections.pop();
        canvas.blocks[4].text = " ИГРЫ! ".to_owned();
        assert!(canvas.workflows().unwrap_err().contains("уже существует"));
        fs::remove_dir_all(dir).unwrap();
    }
}
