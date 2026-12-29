use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use crate::now_ms;

pub const INTENT_TTL_MS: i64 = 24 * 3600 * 1000;
pub const MAX_RESULTS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Intent {
    pub task_id: String,
    pub name: String,
    pub url: String,
    pub expected: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default, alias = "assetId")]
    pub asset_id: i64,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub ts: i64,
    /// 任务类型：空/`github` = 镜像 + 哈希校验；`generic` = 通用下载（完成时不做 SHA-256）
    #[serde(default)]
    pub kind: String,
    /// 原始 GitHub 官方链接（镜像 URL 是 `<mirror>/<origin_url>`），失败换源时用来重建 URL
    #[serde(default)]
    pub origin_url: String,
    /// 候选镜像 base（按健康分排序，最多 6 个）；失败时依次尝试
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// 已经换源重试的次数（0 = 首次任务）
    #[serde(default)]
    pub attempt: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultEntry {
    pub task_id: String,
    pub name: String,
    pub actual: String,
    pub state: String,
    pub trust: String,
    pub ts: i64,
    /// 本次任务使用的镜像 host（归因用）
    #[serde(default)]
    pub host: String,
    /// 扩展传入的期望哈希（失败/冲突时便于排查）
    #[serde(default)]
    pub expected: String,
    /// 官方资产大小（字节；0 = 未知）
    #[serde(default)]
    pub size: i64,
    /// 可读原因：大小异常 / 校验标签 / 下载失败说明
    #[serde(default)]
    pub reason: String,
    /// 换源重试次数
    #[serde(default)]
    pub retry: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IntentStore {
    #[serde(default)]
    pub intents: BTreeMap<String, Intent>,
    #[serde(default)]
    pub results: Vec<ResultEntry>,
}

impl IntentStore {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        let tmp = path.with_extension("json.tmp");
        if let Ok(s) = serde_json::to_string_pretty(self) {
            if fs::write(&tmp, format!("{}\n", s)).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }

    pub fn put(&mut self, intent: Intent) {
        self.prune();
        self.intents.insert(intent.task_id.clone(), intent);
    }

    pub fn take(&mut self, task_id: &str) -> Option<Intent> {
        let intent = self.intents.remove(task_id);
        self.prune();
        intent
    }

    pub fn prune(&mut self) {
        let cut = now_ms() - INTENT_TTL_MS;
        self.intents.retain(|_, v| v.ts == 0 || v.ts >= cut);
    }

    pub fn push_result(&mut self, r: ResultEntry) {
        self.results.insert(0, r);
        self.results.truncate(MAX_RESULTS);
    }

    pub fn results_since(&self, since: i64) -> Vec<&ResultEntry> {
        self.results.iter().filter(|r| r.ts > since).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(id: &str, ts: i64) -> Intent {
        Intent { task_id: id.into(), name: "a.zip".into(), url: "https://github.com/o/r/a.zip".into(),
            expected: "a".repeat(64), source: "api-digest".into(), repo: "o/r".into(), tag: "v1".into(),
            asset_id: 42, size: 100, ts, kind: "github".into(), origin_url: String::new(), mirrors: Vec::new(), attempt: 0 }
    }

    #[test]
    fn put_take_and_ttl() {
        let mut s = IntentStore::default();
        s.put(intent("old", now_ms() - INTENT_TTL_MS - 1000));
        s.put(intent("new", now_ms()));
        assert!(s.take("old").is_none());
        assert_eq!(s.take("new").unwrap().asset_id, 42);
        assert!(s.take("new").is_none());
    }

    #[test]
    fn results_since_filters_and_caps() {
        let mut s = IntentStore::default();
        for i in 1..=5 {
            s.push_result(ResultEntry { task_id: i.to_string(), name: "a".into(), actual: "b".into(),
                state: "ok".into(), trust: "pass".into(), ts: i * 100,
                host: String::new(), expected: String::new(), size: 0, reason: String::new(), retry: 0 });
        }
        assert_eq!(s.results_since(300).len(), 2);
        assert_eq!(s.results_since(500).len(), 0);
    }

    #[test]
    fn camelcase_asset_id_alias() {
        let i: Intent = serde_json::from_str(
            r#"{"task_id":"x","name":"a.zip","url":"https://github.com/o/r/a.zip","expected":"aa","assetId":99}"#).unwrap();
        assert_eq!(i.asset_id, 99);
    }
}
