//! Read-only GraphQL client for Stash. See DESIGN.md section 4 for the traps.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use time::OffsetDateTime;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum StashError {
    #[error("request to Stash failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Stash returned HTTP {0}: {1}")]
    Status(u16, String),
    #[error("Stash GraphQL error: {}", .0.join("; "))]
    GraphQl(Vec<String>),
    #[error("unexpected response from Stash: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("recs is read-only: refusing to send a GraphQL {0} to Stash")]
    ReadOnly(&'static str),
}

#[derive(Clone)]
pub struct Stash {
    http: reqwest::Client,
    endpoint: Url,
    api_key: Option<String>,
}

/// Field set for full and metadata syncs (DESIGN.md section 5).
const SCENE_FIELDS: &str = "id title date created_at updated_at rating100 o_counter play_count \
    play_duration resume_time last_played_at play_history o_history \
    files { duration width height basename } studio { id name } performers { id name } tags { id name }";

/// Field set for activity syncs: activity only.
const ACTIVITY_FIELDS: &str = "id o_counter play_count play_duration resume_time last_played_at \
    play_history o_history";

/// Sort used for paging. Stable, and new scenes land at the end.
const PAGE_SORT: &str = "id";

impl StashScene {
    /// The title, or the primary file's name when the title is empty, as Stash's UI shows it.
    pub fn display_title(&self) -> Option<String> {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .or_else(|| self.files.first().and_then(|f| f.basename.clone()))
    }
}

impl Stash {
    /// `base` is Stash's root URL; `/graphql` is appended if missing.
    pub fn new(base: &str, api_key: Option<String>) -> anyhow::Result<Self> {
        let mut endpoint = Url::parse(base)?;
        if !endpoint.path().trim_end_matches('/').ends_with("/graphql") {
            let path = format!("{}/graphql", endpoint.path().trim_end_matches('/'));
            endpoint.set_path(&path);
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("recs/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            http,
            endpoint,
            api_key,
        })
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    pub async fn query<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
    ) -> Result<T, StashError> {
        if let Some(op) = write_operation(query) {
            return Err(StashError::ReadOnly(op));
        }
        let mut req = self
            .http
            .post(self.endpoint.clone())
            .json(&json!({ "query": query, "variables": variables }));
        if let Some(key) = &self.api_key {
            req = req.header("ApiKey", key);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        // Stash reports GraphQL errors with HTTP 422 or 200; read the body either way.
        let parsed: Result<GraphQlResponse<T>, _> = serde_json::from_str(&body);
        match parsed {
            Ok(GraphQlResponse {
                errors: Some(errors),
                ..
            }) if !errors.is_empty() => Err(StashError::GraphQl(
                errors.into_iter().map(|e| e.message).collect(),
            )),
            Ok(GraphQlResponse {
                data: Some(data), ..
            }) if status.is_success() => Ok(data),
            Ok(_) | Err(_) if !status.is_success() => {
                Err(StashError::Status(status.as_u16(), truncate(&body, 300)))
            }
            Ok(_) => Err(StashError::GraphQl(vec!["response had no data".into()])),
            Err(e) => Err(StashError::Decode(e)),
        }
    }

    pub async fn version(&self) -> Result<String, StashError> {
        #[derive(Deserialize)]
        struct Data {
            version: Version,
        }
        #[derive(Deserialize)]
        struct Version {
            version: Option<String>,
        }
        let d: Data = self.query("{ version { version } }", json!({})).await?;
        Ok(d.version.version.unwrap_or_default())
    }

    /// One page of scenes with the full sync field set. Pages start at 1.
    pub async fn scenes_page(
        &self,
        scene_filter: Option<Value>,
        page: u32,
        per_page: u32,
    ) -> Result<Page<StashScene>, StashError> {
        self.find_scenes(SCENE_FIELDS, scene_filter, page, per_page)
            .await
    }

    /// Which of `ids` still exist in Stash, in order. `findScenes(ids:)` fails the whole
    /// call on any missing ID (DESIGN.md section 4), so drop the ID it names and retry.
    pub async fn existing_scenes(&self, ids: &[i32]) -> Result<Vec<i32>, StashError> {
        #[derive(Deserialize)]
        struct Data {
            #[serde(rename = "findScenes")]
            find_scenes: Page<IdOnly>,
        }
        #[derive(Deserialize)]
        struct IdOnly {
            #[serde(deserialize_with = "de_id")]
            id: i32,
        }
        let mut ids: Vec<i32> = ids.to_vec();
        for _ in 0..10 {
            if ids.is_empty() {
                // An empty list matches the whole library: never send one.
                return Ok(ids);
            }
            let vars = json!({ "ids": ids.iter().map(i32::to_string).collect::<Vec<_>>() });
            let q = "query($ids: [ID!]) { findScenes(ids: $ids, filter: {per_page: -1}) { count scenes { id } } }";
            match self.query::<Data>(q, vars).await {
                Ok(d) => {
                    let found: std::collections::HashSet<i32> =
                        d.find_scenes.scenes.iter().map(|s| s.id).collect();
                    ids.retain(|id| found.contains(id));
                    return Ok(ids);
                }
                Err(StashError::GraphQl(msgs)) => {
                    let missing: Vec<i32> = msgs.iter().filter_map(|m| missing_id(m)).collect();
                    if missing.is_empty() {
                        return Err(StashError::GraphQl(msgs));
                    }
                    ids.retain(|id| !missing.contains(id));
                }
                Err(e) => return Err(e),
            }
        }
        Err(StashError::GraphQl(vec!["too many missing scenes".into()]))
    }

    /// One page of activity for scenes matching `scene_filter`.
    pub async fn activity_page(
        &self,
        scene_filter: Option<Value>,
        page: u32,
        per_page: u32,
    ) -> Result<Page<StashActivity>, StashError> {
        self.find_scenes(ACTIVITY_FIELDS, scene_filter, page, per_page)
            .await
    }

    async fn find_scenes<T: DeserializeOwned>(
        &self,
        fields: &str,
        scene_filter: Option<Value>,
        page: u32,
        per_page: u32,
    ) -> Result<Page<T>, StashError> {
        #[derive(Deserialize)]
        struct Data<T> {
            #[serde(rename = "findScenes")]
            find_scenes: Page<T>,
        }
        let query = format!(
            "query Scenes($filter: FindFilterType, $scene_filter: SceneFilterType) {{ \
             findScenes(filter: $filter, scene_filter: $scene_filter) {{ count scenes {{ {fields} }} }} }}"
        );
        let vars = json!({
            "filter": { "page": page, "per_page": per_page, "sort": PAGE_SORT, "direction": "ASC" },
            "scene_filter": scene_filter.unwrap_or_else(|| json!({})),
        });
        let d: Data<T> = self.query(&query, vars).await?;
        Ok(d.find_scenes)
    }
}

/// Scene filter matching every scene with any activity (DESIGN.md section 4, verified).
pub fn activity_filter() -> Value {
    json!({
        "play_count": { "value": 0, "modifier": "GREATER_THAN" },
        "OR": {
            "resume_time": { "value": 0, "modifier": "GREATER_THAN" },
            "OR": { "o_counter": { "value": 0, "modifier": "GREATER_THAN" } }
        }
    })
}

/// Scene filter for scenes updated after `since`.
pub fn updated_since_filter(since: OffsetDateTime) -> Value {
    let ts = since
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    json!({ "updated_at": { "value": ts, "modifier": "GREATER_THAN" } })
}

/// Returns the operation type if `query` is anything but a read. recs never writes to
/// Stash (DESIGN.md section 14); this makes a write impossible to add by accident.
fn write_operation(query: &str) -> Option<&'static str> {
    let first = query
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let keyword: String = first
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    match keyword.as_str() {
        "" | "query" => None,
        "mutation" => Some("mutation"),
        "subscription" => Some("subscription"),
        _ => Some("unrecognised operation"),
    }
}

/// The ID in Stash's "scene with id 9999 not found" error.
fn missing_id(msg: &str) -> Option<i32> {
    let rest = msg.split("scene with id ").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

#[derive(Deserialize)]
struct GraphQlResponse<T> {
    data: Option<T>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Deserialize)]
struct GraphQlError {
    message: String,
}

#[derive(Debug, Deserialize)]
pub struct Page<T> {
    pub count: u64,
    pub scenes: Vec<T>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StashScene {
    #[serde(deserialize_with = "de_id")]
    pub id: i32,
    pub title: Option<String>,
    pub date: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    pub rating100: Option<i32>,
    #[serde(flatten)]
    pub activity: Activity,
    #[serde(default)]
    pub files: Vec<StashFile>,
    pub studio: Option<Named>,
    #[serde(default)]
    pub performers: Vec<Named>,
    #[serde(default)]
    pub tags: Vec<Named>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StashActivity {
    #[serde(deserialize_with = "de_id")]
    pub id: i32,
    #[serde(flatten)]
    pub activity: Activity,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Activity {
    pub o_counter: Option<i32>,
    pub play_count: Option<i32>,
    pub play_duration: Option<f64>,
    pub resume_time: Option<f64>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub last_played_at: Option<OffsetDateTime>,
    #[serde(default, deserialize_with = "de_times")]
    pub play_history: Vec<OffsetDateTime>,
    #[serde(default, deserialize_with = "de_times")]
    pub o_history: Vec<OffsetDateTime>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StashFile {
    pub duration: Option<f64>,
    #[serde(default)]
    pub width: Option<i32>,
    pub height: Option<i32>,
    #[serde(default)]
    pub basename: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Named {
    #[serde(deserialize_with = "de_id")]
    pub id: i32,
    pub name: String,
}

/// GraphQL IDs arrive as strings.
fn de_id<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        S(String),
        N(i32),
    }
    match Id::deserialize(d)? {
        Id::S(s) => s.parse().map_err(serde::de::Error::custom),
        Id::N(n) => Ok(n),
    }
}

fn de_times<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<OffsetDateTime>, D::Error> {
    let raw: Option<Vec<String>> = Option::deserialize(d)?;
    raw.unwrap_or_default()
        .iter()
        .map(|s| {
            OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
                .map_err(serde::de::Error::custom)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_scene() {
        let v = json!({
            "id": "42", "title": "t", "date": null,
            "created_at": "2025-01-02T03:04:05Z", "updated_at": "2025-01-03T03:04:05+01:00",
            "rating100": 80, "o_counter": 1, "play_count": 2, "play_duration": 100.5,
            "resume_time": 12.0, "last_played_at": "2025-02-01T00:00:00Z",
            "play_history": ["2025-01-31T00:00:00Z", "2025-02-01T00:00:00Z"], "o_history": [],
            "files": [{"duration": 600.0, "height": 1080}],
            "studio": {"id": "3", "name": "S"},
            "performers": [{"id": "7", "name": "P"}], "tags": [{"id": "9", "name": "T"}]
        });
        let s: StashScene = serde_json::from_value(v).unwrap();
        assert_eq!(s.id, 42);
        assert_eq!(s.activity.play_history.len(), 2);
        assert_eq!(s.studio.unwrap().id, 3);
        assert_eq!(s.files[0].height, Some(1080));
    }

    #[test]
    fn tolerates_missing_activity() {
        let v = json!({
            "id": "1", "title": null, "date": null,
            "created_at": "2025-01-02T03:04:05Z", "updated_at": "2025-01-02T03:04:05Z",
            "rating100": null, "o_counter": null, "play_count": null, "play_duration": null,
            "resume_time": null, "last_played_at": null, "play_history": null, "o_history": null,
            "files": [], "studio": null, "performers": [], "tags": []
        });
        let s: StashScene = serde_json::from_value(v).unwrap();
        assert_eq!(s.activity, Activity::default());
    }

    #[test]
    fn only_reads_are_allowed() {
        assert_eq!(write_operation("{ version { version } }"), None);
        assert_eq!(
            write_operation("query Scenes($f: X) { findScenes { count } }"),
            None
        );
        assert_eq!(write_operation("  # comment\n query { a }"), None);
        assert_eq!(
            write_operation("mutation { sceneUpdate(input: {}) { id } }"),
            Some("mutation")
        );
        assert_eq!(
            write_operation("\n  mutation($id: ID!) { x }"),
            Some("mutation")
        );
        assert_eq!(
            write_operation("subscription { jobsSubscribe { type } }"),
            Some("subscription")
        );
        assert!(write_operation("fragment F on Scene { id } mutation { x }").is_some());
    }

    #[tokio::test]
    async fn refuses_to_send_a_mutation() {
        // No server listens on this port: a request would fail differently.
        let s = Stash::new("http://127.0.0.1:9", None).unwrap();
        let r = s
            .query::<Value>("mutation { metadataScan(input: {}) }", json!({}))
            .await;
        assert!(matches!(r, Err(StashError::ReadOnly("mutation"))));
    }

    #[test]
    fn reads_the_missing_id_from_stash_errors() {
        assert_eq!(missing_id("scene with id 9999 not found"), Some(9999));
        assert_eq!(
            missing_id("input: findScenes scene with id 12 not found"),
            Some(12)
        );
        assert_eq!(missing_id("duplicate id found"), None);
    }

    #[test]
    fn appends_graphql_path() {
        let s = Stash::new("http://stash:80", None).unwrap();
        assert_eq!(s.endpoint().as_str(), "http://stash/graphql");
        let s = Stash::new("http://stash/graphql", None).unwrap();
        assert_eq!(s.endpoint().as_str(), "http://stash/graphql");
    }
}
