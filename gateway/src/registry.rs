use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Provider {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub docs_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Value>,
}

#[derive(Debug, Clone)]
pub enum Exec {
    Hosted {
        backend: String,
        repo_id: String,
    },
    Native {
        backend: String,
    },
    Connector {
        base_url: Option<String>,
        auth: Option<Value>,
        spec: Value,
    },
}

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub id: String,
    pub provider: String,
    pub backend: String,
    pub repo_id: String,
    pub name: String,
    pub description: String,
    pub category: String,
    pub tags: Vec<String>,
    pub keywords: Vec<String>,
    pub aliases: Vec<String>,
    pub price_micros: i64,
    pub input_schema: Value,
    pub free: bool,
    pub exec: Exec,
}

impl Endpoint {
    pub fn required(&self) -> Vec<String> {
        self.input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn price_usd(&self) -> f64 {
        self.price_micros as f64 / 1_000_000.0
    }

    pub fn is_free(&self) -> bool {
        self.free
    }

    /// Hosted and native endpoints are read-only; connector rows follow
    /// `spec.method` (GET/HEAD/OPTIONS read, everything else mutates).
    pub fn is_read_only(&self) -> bool {
        match &self.exec {
            Exec::Hosted { .. } | Exec::Native { .. } => true,
            Exec::Connector { spec, .. } => matches!(
                spec.get("method")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .map(str::to_ascii_uppercase)
                    .as_deref(),
                Some("GET" | "HEAD" | "OPTIONS")
            ),
        }
    }
}

#[derive(Debug, Deserialize)]
struct HostedEndpoint {
    id: String,
    provider: String,
    backend: String,
    repo_id: String,
    name: String,
    #[serde(default)]
    description: String,
    category: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    input_schema: Value,
}

#[derive(Debug, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    providers: Vec<Provider>,
    #[serde(default)]
    endpoints: Vec<HostedEndpoint>,
}

/// The control plane's live catalog snapshot (`GET /internal/catalog`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CatalogSnapshot {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub providers: Vec<Provider>,
    #[serde(default)]
    pub endpoints: Vec<SnapshotEndpoint>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SnapshotEndpoint {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub price_micros: i64,
    #[serde(default)]
    pub free: bool,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub spec: Value,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub auth: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct Registry {
    pub providers: Vec<Provider>,
    pub endpoints: Vec<Endpoint>,
    pub servers: BTreeMap<String, String>,
    pub by_id: HashMap<String, usize>,
    pub by_alias: HashMap<String, usize>,
    pub provider_by_id: HashMap<String, usize>,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoverQuery {
    pub query: Option<String>,
    pub provider: Option<String>,
    pub category: Option<String>,
    pub tag: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Discovered {
    pub index: usize,
    pub score: i64,
    pub matched: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DiscoverPage {
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub items: Vec<Discovered>,
}

fn parse_servers(servers_json: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let servers: BTreeMap<String, String> =
        serde_json::from_str(servers_json).context("parsing servers.json")?;
    for (name, url) in &servers {
        let parsed = reqwest::Url::parse(url)
            .with_context(|| format!("servers.json has an invalid URL for {name}: {url:?}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("servers.json URL for {name} must be http(s): {url:?}");
        }
    }
    Ok(servers)
}

impl Registry {
    pub fn load(registry_path: &Path, servers_path: &Path) -> anyhow::Result<Self> {
        let registry_text = std::fs::read_to_string(registry_path)
            .with_context(|| format!("reading registry {}", registry_path.display()))?;
        let servers_text = std::fs::read_to_string(servers_path)
            .with_context(|| format!("reading servers {}", servers_path.display()))?;
        Self::from_json(&registry_text, &servers_text)
            .with_context(|| format!("loading registry from {}", registry_path.display()))
    }

    pub fn from_json(registry_json: &str, servers_json: &str) -> anyhow::Result<Self> {
        let file: RegistryFile =
            serde_json::from_str(registry_json).context("parsing registry.json")?;
        let servers = parse_servers(servers_json)?;

        let providers = file.providers;
        let provider_by_id: HashMap<String, usize> = providers
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.clone(), i))
            .collect();

        let mut by_id = HashMap::new();
        let mut by_alias = HashMap::new();
        let mut endpoints = Vec::with_capacity(file.endpoints.len());
        for ep in file.endpoints {
            if !provider_by_id.contains_key(&ep.provider) {
                bail!(
                    "endpoint {} references unknown provider {:?}",
                    ep.id,
                    ep.provider
                );
            }
            if !servers.contains_key(&ep.backend) {
                bail!(
                    "endpoint {} references unknown backend {:?}",
                    ep.id,
                    ep.backend
                );
            }
            let index = endpoints.len();
            if by_id.insert(ep.id.clone(), index).is_some() {
                bail!("duplicate endpoint id {:?}", ep.id);
            }
            if by_alias.insert(ep.repo_id.clone(), index).is_some() {
                bail!("duplicate repo_id {:?}", ep.repo_id);
            }
            endpoints.push(Endpoint {
                id: ep.id,
                provider: ep.provider,
                backend: ep.backend.clone(),
                repo_id: ep.repo_id.clone(),
                name: ep.name,
                description: ep.description,
                category: ep.category,
                tags: ep.tags,
                keywords: ep.keywords,
                aliases: ep.aliases,
                price_micros: 0,
                input_schema: ep.input_schema,
                free: true,
                exec: Exec::Hosted {
                    backend: ep.backend,
                    repo_id: ep.repo_id,
                },
            });
        }

        Ok(Self {
            providers,
            endpoints,
            servers,
            by_id,
            by_alias,
            provider_by_id,
        })
    }

    /// Merges a live control-plane snapshot into the hosted registry. Hosted
    /// entries win on id collisions; snapshot rows keep their own optional
    /// discovery metadata (trimmed, blanks dropped) and only hosted rows
    /// populate `by_alias`.
    pub fn with_snapshot(&self, snapshot: &CatalogSnapshot) -> Self {
        let mut providers = self.providers.clone();
        let mut provider_ids: HashSet<String> = providers.iter().map(|p| p.id.clone()).collect();
        for provider in &snapshot.providers {
            if provider_ids.insert(provider.id.clone()) {
                providers.push(provider.clone());
            }
        }

        let snapshot_providers: HashMap<&str, &Provider> = snapshot
            .providers
            .iter()
            .map(|p| (p.id.as_str(), p))
            .collect();

        let mut endpoints = self.endpoints.clone();
        let mut by_id: HashMap<String, usize> = self
            .endpoints
            .iter()
            .enumerate()
            .map(|(i, ep)| (ep.id.clone(), i))
            .collect();

        for ep in &snapshot.endpoints {
            if by_id.contains_key(&ep.id) {
                continue;
            }
            let provider = snapshot_providers.get(ep.provider.as_str()).copied();
            let exec = match ep.kind.as_str() {
                "native" => Exec::Native {
                    backend: "openoid-native".to_string(),
                },
                "http" => Exec::Connector {
                    base_url: ep
                        .base_url
                        .clone()
                        .or_else(|| provider.and_then(|p| p.base_url.clone())),
                    auth: ep
                        .auth
                        .clone()
                        .or_else(|| provider.and_then(|p| p.auth.clone())),
                    spec: ep.spec.clone(),
                },
                _ => continue,
            };
            let backend = match &exec {
                Exec::Native { backend } => backend.clone(),
                _ => String::new(),
            };
            let index = endpoints.len();
            by_id.insert(ep.id.clone(), index);
            endpoints.push(Endpoint {
                id: ep.id.clone(),
                provider: ep.provider.clone(),
                backend,
                repo_id: ep.id.clone(),
                name: ep.name.clone(),
                description: ep.description.clone(),
                category: ep.category.clone(),
                tags: ep.tags.clone(),
                keywords: clean_metadata(&ep.keywords),
                aliases: clean_metadata(&ep.aliases),
                price_micros: ep.price_micros,
                input_schema: ep.input_schema.clone(),
                free: ep.free,
                exec,
            });
        }

        let provider_by_id: HashMap<String, usize> = providers
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.clone(), i))
            .collect();
        let mut by_alias = HashMap::new();
        for (i, ep) in endpoints.iter().enumerate() {
            if let Exec::Hosted { repo_id, .. } = &ep.exec {
                by_alias.insert(repo_id.clone(), i);
            }
        }

        Self {
            providers,
            endpoints,
            servers: self.servers.clone(),
            by_id,
            by_alias,
            provider_by_id,
        }
    }

    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.provider_by_id.get(id).map(|&i| &self.providers[i])
    }

    /// Accepts the canonical id, a hosted endpoint's raw repo id, or any
    /// spelling that normalises to the canonical id.
    pub fn resolve(&self, input: &str) -> Option<&Endpoint> {
        let trimmed = input.trim();
        if let Some(&i) = self.by_id.get(trimmed) {
            return Some(&self.endpoints[i]);
        }
        if let Some(&i) = self.by_alias.get(trimmed) {
            return Some(&self.endpoints[i]);
        }
        let normalized = normalize_endpoint_id(trimmed)?;
        self.by_id.get(&normalized).map(|&i| &self.endpoints[i])
    }

    pub fn categories(&self) -> BTreeMap<&str, usize> {
        let mut rows = BTreeMap::new();
        for ep in &self.endpoints {
            *rows.entry(ep.category.as_str()).or_insert(0) += 1;
        }
        rows
    }

    pub fn discover(&self, query: &DiscoverQuery) -> DiscoverPage {
        let q = query.query.as_deref().unwrap_or("").trim().to_lowercase();
        let tokens: Vec<String> = q
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| t.len() > 2 && !is_stopword(t))
            .map(str::to_string)
            .collect();
        let token_regexes: Vec<Regex> = tokens
            .iter()
            .filter_map(|t| Regex::new(&format!(r"\b{}\b", regex::escape(t))).ok())
            .collect();

        let provider = non_empty(query.provider.as_deref());
        let category = non_empty(query.category.as_deref());
        let tag = non_empty(query.tag.as_deref());

        let mut scored: Vec<Discovered> = Vec::new();
        for (index, ep) in self.endpoints.iter().enumerate() {
            if provider.is_some_and(|p| ep.provider != p)
                || category.is_some_and(|c| ep.category != c)
                || tag.is_some_and(|t| !ep.tags.iter().any(|x| x == t))
            {
                continue;
            }
            if q.is_empty() {
                scored.push(Discovered {
                    index,
                    score: 0,
                    matched: Vec::new(),
                });
                continue;
            }

            let name = norm(&ep.name.to_lowercase());
            let desc = norm(&ep.description.to_lowercase());
            let id = norm(&ep.id.to_lowercase());
            let tags = norm(&ep.tags.join(" ").to_lowercase());
            let keywords = norm(&ep.keywords.join(" ").to_lowercase());
            let aliases = norm(&ep.aliases.join(" ").to_lowercase());
            let mut score: i64 = 0;
            let mut matched = Vec::new();
            if name.contains(&q) {
                score += 6;
            }
            if desc.contains(&q) {
                score += 3;
            }
            if id.contains(&q) {
                score += 2;
            }
            for (token, re) in tokens.iter().zip(token_regexes.iter()) {
                let mut hit = false;
                if re.is_match(&name) {
                    score += 3;
                    hit = true;
                }
                if re.is_match(&tags) {
                    score += 2;
                    hit = true;
                }
                if re.is_match(&keywords) {
                    score += 2;
                    hit = true;
                }
                if re.is_match(&aliases) {
                    score += 2;
                    hit = true;
                }
                if re.is_match(&ep.category) {
                    score += 2;
                    hit = true;
                }
                if re.is_match(&desc) {
                    score += 1;
                    hit = true;
                }
                if hit {
                    matched.push(token.clone());
                }
            }
            if score > 0 {
                scored.push(Discovered {
                    index,
                    score,
                    matched,
                });
            }
        }

        scored.sort_by(|a, b| {
            let ea = &self.endpoints[a.index];
            let eb = &self.endpoints[b.index];
            b.score
                .cmp(&a.score)
                .then_with(|| ea.price_micros.cmp(&eb.price_micros))
                .then_with(|| ea.id.cmp(&eb.id))
        });

        let offset = query.offset.unwrap_or(0).max(0) as usize;
        let limit = match query.limit {
            None | Some(0) => 20,
            Some(v) => v.clamp(1, 200) as usize,
        };
        let total = scored.len();
        let items = scored.into_iter().skip(offset).take(limit).collect();
        DiscoverPage {
            total,
            offset,
            limit,
            items,
        }
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

fn clean_metadata(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "the" | "and" | "for" | "with" | "all" | "any" | "how" | "can" | "you"
    )
}

/// Collapses every run of non-alphanumeric characters into a single space,
/// matching Openoid's `norm` used by discovery scoring.
fn norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_gap = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            in_gap = false;
        } else if !in_gap {
            out.push(' ');
            in_gap = true;
        }
    }
    out
}

/// Canonicalises an endpoint spelling: `slug(provider)--lower(operation)` with
/// a leading `~` stripped and `-` mapped to `_`, plus the yahoo-finance-free alias.
pub fn normalize_endpoint_id(input: &str) -> Option<String> {
    let lower = input.trim().to_lowercase();
    let (provider_raw, operation_raw) = lower.split_once("--")?;
    let slug = slugify(provider_raw);
    let slug = match slug.as_str() {
        "yahoo_finance_free" => "yahoo_finance".to_string(),
        _ => slug,
    };
    let operation = operation_raw
        .strip_prefix('~')
        .unwrap_or(operation_raw)
        .replace('-', "_");
    if slug.is_empty() || operation.is_empty() {
        return None;
    }
    Some(format!("{slug}--{operation}"))
}

fn slugify(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_gap = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            in_gap = false;
        } else if !in_gap {
            out.push('_');
            in_gap = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    const REGISTRY_JSON: &str = include_str!("../tests/fixtures/registry.json");
    const SNAPSHOT_JSON: &str = include_str!("../tests/fixtures/catalog_snapshot.json");

    fn snapshot() -> CatalogSnapshot {
        serde_json::from_str(SNAPSHOT_JSON).unwrap()
    }

    fn fixture() -> Registry {
        let servers = servers_for_all_backends(REGISTRY_JSON);
        Registry::from_json(REGISTRY_JSON, &servers).unwrap()
    }

    fn servers_for_all_backends(registry_json: &str) -> String {
        let value: Value = serde_json::from_str(registry_json).unwrap();
        let mut servers = serde_json::Map::new();
        for ep in value["endpoints"].as_array().unwrap() {
            let backend = ep["backend"].as_str().unwrap();
            servers.insert(backend.to_string(), json!(format!("http://{backend}:8080")));
        }
        Value::Object(servers).to_string()
    }

    #[test]
    fn loads_full_fixture() {
        let reg = fixture();
        assert_eq!(reg.endpoints.len(), 122);
        assert_eq!(reg.providers.len(), 14);
        assert_eq!(reg.servers.len(), 14);
        assert_eq!(reg.categories().len(), 8);
        assert_eq!(reg.categories()["equities"], 26);
        assert_eq!(reg.categories()["automotive"], 27);
    }

    #[test]
    fn every_canonical_and_raw_id_resolves() {
        let reg = fixture();
        let mut seen = HashSet::new();
        for ep in &reg.endpoints {
            let canonical = reg.resolve(&ep.id).expect("canonical resolves");
            assert_eq!(canonical.id, ep.id);
            assert_eq!(canonical.repo_id, ep.repo_id);
            let raw = reg.resolve(&ep.repo_id).expect("raw resolves");
            assert_eq!(raw.id, ep.id);
            assert!(seen.insert(ep.id.clone()));
        }
        assert_eq!(seen.len(), 122);
    }

    #[test]
    fn samples_of_aliases_and_normalisation() {
        let reg = fixture();
        assert_eq!(
            reg.resolve("nasdaq--get_stock_quote").unwrap().id,
            "nasdaq--get_stock_quote"
        );
        let aaa = reg.resolve("aaa_gas_prices--get_national_average").unwrap();
        assert_eq!(aaa.id, "aaa_gas_prices--get_national_average");
        assert_eq!(aaa.repo_id, "aaa-gas-prices--~get_national_average");
        assert_eq!(
            reg.resolve("aaa-gas-prices--~get_national_average")
                .unwrap()
                .id,
            "aaa_gas_prices--get_national_average"
        );
        assert_eq!(
            reg.resolve("web3_career--get_company_jobs")
                .unwrap()
                .repo_id,
            "web3.career--~get_company_jobs"
        );
        assert_eq!(
            reg.resolve("web3.career--~get_company_jobs").unwrap().id,
            "web3_career--get_company_jobs"
        );
        assert_eq!(
            reg.resolve("ycombinator--get-company").unwrap().id,
            "ycombinator--get_company"
        );
        let yahoo = reg.resolve("yahoo_finance--get_quote").unwrap();
        assert_eq!(yahoo.id, "yahoo_finance--get_quote");
        assert_eq!(yahoo.repo_id, "yahoo-finance-free--get-quote");
        assert_eq!(
            reg.resolve("yahoo-finance-free--get-quote").unwrap().id,
            "yahoo_finance--get_quote"
        );
        assert_eq!(
            reg.resolve("yahoo-finance-free--~get_quote").unwrap().id,
            "yahoo_finance--get_quote"
        );
        assert_eq!(
            normalize_endpoint_id("aaa_gas_prices--~get_national_average").as_deref(),
            Some("aaa_gas_prices--get_national_average")
        );
        assert!(reg.resolve("nope--nope").is_none());
        assert!(reg.resolve("").is_none());
    }

    #[test]
    fn discover_ranks_stock_quote_first() {
        let reg = fixture();
        let page = reg.discover(&DiscoverQuery {
            query: Some("stock quote".into()),
            ..Default::default()
        });
        assert!(page.total > 0);
        let top = &reg.endpoints[page.items[0].index];
        assert_eq!(top.id, "nasdaq--get_stock_quote");
        assert_eq!(page.items[0].score, 19);
        assert_eq!(
            page.items[0].matched,
            vec!["stock".to_string(), "quote".to_string()]
        );
        // Cards carry no schema; ranking counts only small matches.
        assert!(page.items.len() <= 20);
    }

    #[test]
    fn discover_keywords_rank_provider_cases() {
        let reg = fixture();
        let vin = reg.discover(&DiscoverQuery {
            query: Some("VIN decode".into()),
            ..Default::default()
        });
        let vin_top = &reg.endpoints[vin.items[0].index];
        assert!(
            vin_top.id.starts_with("carfax--"),
            "VIN decode ranked {} first",
            vin_top.id
        );

        let air = reg.discover(&DiscoverQuery {
            query: Some("air quality".into()),
            ..Default::default()
        });
        let air_top = &reg.endpoints[air.items[0].index];
        assert!(
            air_top.id.starts_with("iqair--"),
            "air quality ranked {} first",
            air_top.id
        );

        assert!(!vin_top.keywords.is_empty());
        assert!(!vin_top.aliases.is_empty());
    }

    #[test]
    fn discover_empty_query_returns_all_with_zero_score() {
        let reg = fixture();
        let page = reg.discover(&DiscoverQuery::default());
        assert_eq!(page.total, 122);
        assert_eq!(page.items.len(), 20);
        assert_eq!(page.offset, 0);
        assert_eq!(page.limit, 20);
        assert!(
            page.items
                .iter()
                .all(|i| i.score == 0 && i.matched.is_empty())
        );
    }

    #[test]
    fn discover_filters_and_pagination() {
        let reg = fixture();
        let page = reg.discover(&DiscoverQuery {
            provider: Some("nasdaq".into()),
            limit: Some(5),
            offset: Some(2),
            ..Default::default()
        });
        assert_eq!(page.total, 20);
        assert_eq!(page.limit, 5);
        assert_eq!(page.offset, 2);
        assert_eq!(page.items.len(), 5);
        assert!(
            page.items
                .iter()
                .all(|i| reg.endpoints[i.index].provider == "nasdaq")
        );

        let page = reg.discover(&DiscoverQuery {
            category: Some("automotive".into()),
            tag: Some("free".into()),
            limit: Some(200),
            ..Default::default()
        });
        assert_eq!(page.total, 27);

        let page = reg.discover(&DiscoverQuery {
            tag: Some("nonexistent".into()),
            ..Default::default()
        });
        assert_eq!(page.total, 0);
        assert!(page.items.is_empty());
    }

    #[test]
    fn discover_clamps_limit_and_offset() {
        let reg = fixture();
        let page = reg.discover(&DiscoverQuery {
            limit: Some(0),
            ..Default::default()
        });
        assert_eq!(page.limit, 20);

        let page = reg.discover(&DiscoverQuery {
            limit: Some(500),
            ..Default::default()
        });
        assert_eq!(page.limit, 200);
        assert_eq!(page.items.len(), 122);

        let page = reg.discover(&DiscoverQuery {
            limit: Some(-4),
            ..Default::default()
        });
        assert_eq!(page.limit, 1);
        assert_eq!(page.items.len(), 1);

        let page = reg.discover(&DiscoverQuery {
            offset: Some(-7),
            ..Default::default()
        });
        assert_eq!(page.offset, 0);
    }

    #[test]
    fn discover_word_boundaries_and_stopwords() {
        let reg = fixture();
        // "no" is too short and "the" is a stopword, so they must not enter tokens.
        let page = reg.discover(&DiscoverQuery {
            query: Some("the no".into()),
            ..Default::default()
        });
        assert_eq!(page.total, 0);

        let page = reg.discover(&DiscoverQuery {
            query: Some("vin".into()),
            ..Default::default()
        });
        assert!(page.total > 0);
        // "vin" must match word-bounded only, never inside "giving" or similar words.
        for item in &page.items {
            let ep = &reg.endpoints[item.index];
            let hay = format!(
                "{} {} {} {} {}",
                ep.name,
                ep.description,
                ep.tags.join(" "),
                ep.keywords.join(" "),
                ep.aliases.join(" ")
            )
            .to_lowercase();
            assert!(hay.contains("vin"), "unexpected hit {}", ep.id);
        }
    }

    #[test]
    fn merges_snapshot_providers_and_endpoints_without_hosted_collisions() {
        let hosted = fixture();
        let snapshot = snapshot();
        let merged = hosted.with_snapshot(&snapshot);
        assert_eq!(hosted.endpoints.len(), 122);
        assert_eq!(merged.endpoints.len(), 126);
        assert_eq!(merged.providers.len(), 16);
        assert_eq!(merged.endpoints.iter().filter(|e| e.is_free()).count(), 123);
        assert_eq!(merged.categories().len(), 10);
        assert_eq!(merged.categories()["equities"], 26);

        // The hosted endpoint wins the id collision with the snapshot row.
        let nasdaq = merged.resolve("nasdaq--get_stock_quote").unwrap();
        assert_eq!(nasdaq.provider, "nasdaq");
        assert_ne!(nasdaq.name, "Colliding snapshot row");
        assert_eq!(
            merged
                .endpoints
                .iter()
                .filter(|e| e.id == "nasdaq--get_stock_quote")
                .count(),
            1
        );

        // Hosted raw repo ids still resolve as aliases; snapshot rows resolve by
        // their canonical id only.
        assert_eq!(
            merged
                .resolve("aaa-gas-prices--~get_national_average")
                .unwrap()
                .id,
            "aaa_gas_prices--get_national_average"
        );
        assert!(merged.resolve("acme--get_thing").is_some());
        assert!(merged.provider("acme").is_some());
        assert!(merged.provider("nativeco").is_some());
    }

    #[test]
    fn snapshot_endpoints_carry_native_and_connector_exec_kinds() {
        let merged = fixture().with_snapshot(&snapshot());

        let connector = merged.resolve("acme--get_thing").unwrap();
        assert!(!connector.is_free());
        assert!(connector.is_read_only());
        assert!(!merged.resolve("acme--pay_unitized").unwrap().is_read_only());
        assert_eq!(connector.price_micros, 1000);
        assert_eq!(connector.keywords, vec!["widget", "sprocket"]);
        assert_eq!(connector.aliases, vec!["widget", "gizmo"]);
        match &connector.exec {
            Exec::Connector {
                base_url,
                auth,
                spec,
            } => {
                assert_eq!(base_url.as_deref(), Some("https://api.acme.example.com"));
                assert_eq!(auth.as_ref().unwrap()["in"], "header");
                assert_eq!(auth.as_ref().unwrap()["name"], "X-API-Key");
                assert_eq!(spec["path"], "/things/{id}");
            }
            other => panic!("expected connector exec, got {other:?}"),
        }

        let native = merged.resolve("nativeco--compute").unwrap();
        assert!(!native.is_free());
        assert!(native.is_read_only());
        assert_eq!(native.backend, "openoid-native");
        assert_eq!(native.keywords, vec!["spreadsheet"]);
        assert_eq!(native.aliases, vec!["calculator"]);
        assert!(matches!(
            &native.exec,
            Exec::Native { backend } if backend == "openoid-native"
        ));

        let free_native = merged.resolve("nativeco--ping").unwrap();
        assert!(free_native.is_free());
        assert!(free_native.is_read_only());
        assert!(free_native.keywords.is_empty());
        assert!(free_native.aliases.is_empty());

        let hosted = merged.resolve("nasdaq--get_stock_quote").unwrap();
        assert!(hosted.is_free());
        assert!(hosted.is_read_only());
        assert_eq!(hosted.price_micros, 0);
        match &hosted.exec {
            Exec::Hosted { backend, repo_id } => {
                assert_eq!(backend, "nasdaq");
                assert_eq!(repo_id, "nasdaq--get_stock_quote");
            }
            other => panic!("expected hosted exec, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_discovery_ranks_by_keywords_and_aliases() {
        let merged = fixture().with_snapshot(&snapshot());

        let cases = [
            ("sprocket", "acme--get_thing", 2),
            ("gizmo", "acme--get_thing", 2),
            ("widget", "acme--get_thing", 4),
            ("spreadsheet", "nativeco--compute", 2),
            ("calculator", "nativeco--compute", 2),
        ];
        for (query, expected_id, expected_score) in cases {
            let page = merged.discover(&DiscoverQuery {
                query: Some(query.into()),
                ..Default::default()
            });
            assert_eq!(page.total, 1, "query {query:?} matched {}", page.total);
            let item = &page.items[0];
            assert_eq!(merged.endpoints[item.index].id, expected_id);
            assert_eq!(item.score, expected_score, "score for {query:?}");
            assert_eq!(item.matched, vec![query.to_string()]);
        }

        // Word-bounded: a keyword prefix must not match.
        let page = merged.discover(&DiscoverQuery {
            query: Some("sprockets".into()),
            ..Default::default()
        });
        assert_eq!(page.total, 0);
    }

    #[test]
    fn snapshot_metadata_is_trimmed_and_absent_fields_default_empty() {
        let snapshot: CatalogSnapshot = serde_json::from_value(json!({
            "providers": [{"id": "acme", "name": "Acme"}],
            "endpoints": [
                {
                    "id": "acme--with_meta",
                    "provider": "acme",
                    "name": "With meta",
                    "kind": "http",
                    "keywords": [" widget ", "", "   ", "sprocket"],
                    "aliases": ["\t gizmo ", "\n"],
                    "spec": {}
                },
                {
                    "id": "acme--without_meta",
                    "provider": "acme",
                    "name": "Without meta",
                    "kind": "http",
                    "spec": {}
                }
            ]
        }))
        .unwrap();
        let merged = fixture().with_snapshot(&snapshot);
        let with_meta = merged.resolve("acme--with_meta").unwrap();
        assert_eq!(with_meta.keywords, vec!["widget", "sprocket"]);
        assert_eq!(with_meta.aliases, vec!["gizmo"]);
        let without_meta = merged.resolve("acme--without_meta").unwrap();
        assert!(without_meta.keywords.is_empty());
        assert!(without_meta.aliases.is_empty());
    }

    #[test]
    fn merged_discovery_keeps_hosted_weights_and_finds_snapshot_rows() {
        let merged = fixture().with_snapshot(&snapshot());

        let page = merged.discover(&DiscoverQuery {
            query: Some("stock quote".into()),
            ..Default::default()
        });
        let top = &merged.endpoints[page.items[0].index];
        assert_eq!(top.id, "nasdaq--get_stock_quote");
        assert_eq!(page.items[0].score, 19);

        let page = merged.discover(&DiscoverQuery {
            query: Some("native computation".into()),
            ..Default::default()
        });
        assert!(
            page.items
                .iter()
                .any(|item| merged.endpoints[item.index].id == "nativeco--compute"),
            "snapshot endpoints are discoverable"
        );

        let page = merged.discover(&DiscoverQuery {
            provider: Some("acme".into()),
            ..Default::default()
        });
        assert_eq!(page.total, 2);
        assert_eq!(page.items[0].score, 0);
    }

    #[test]
    fn connector_read_only_follows_spec_method() {
        let methods = [
            ("get", true),
            ("HEAD", true),
            (" options ", true),
            ("POST", false),
            ("put", false),
            ("PATCH", false),
            ("DELETE", false),
        ];
        let endpoints: Vec<SnapshotEndpoint> = methods
            .iter()
            .enumerate()
            .map(|(i, (method, _))| {
                serde_json::from_value(json!({
                    "id": format!("up--m{i}"),
                    "provider": "up",
                    "name": "Method",
                    "kind": "http",
                    "free": true,
                    "spec": { "method": method, "path": "/x" },
                    "input_schema": { "type": "object" }
                }))
                .unwrap()
            })
            .collect();
        let snapshot = CatalogSnapshot {
            providers: vec![Provider {
                id: "up".into(),
                name: "Up".into(),
                description: String::new(),
                url: None,
                docs_url: None,
                base_url: Some("https://up.example.com".into()),
                auth: None,
            }],
            endpoints,
            ..Default::default()
        };
        let merged = fixture().with_snapshot(&snapshot);
        for (i, (method, read_only)) in methods.iter().enumerate() {
            let ep = merged.resolve(&format!("up--m{i}")).unwrap();
            assert_eq!(ep.is_read_only(), *read_only, "method {method}");
        }
    }

    #[test]
    fn snapshot_ignores_unknown_kinds() {
        let snapshot = CatalogSnapshot {
            version: None,
            generated_at: None,
            providers: vec![],
            endpoints: vec![
                serde_json::from_value(json!({
                    "id": "acme--weird",
                    "provider": "acme",
                    "name": "Weird",
                    "kind": "grpc",
                    "free": true,
                    "spec": {}
                }))
                .unwrap(),
            ],
        };
        let merged = fixture().with_snapshot(&snapshot);
        assert_eq!(merged.endpoints.len(), 122);
        assert!(merged.resolve("acme--weird").is_none());
    }

    #[test]
    fn rejects_bad_registries() {
        let servers = r#"{"b": "http://b:8080"}"#;
        let unknown_provider = r#"{"providers": [], "endpoints": [{"id":"p--x","provider":"p","backend":"b","repo_id":"p--x","name":"X","category":"c"}]}"#;
        assert!(Registry::from_json(unknown_provider, servers).is_err());

        let unknown_backend = r#"{"providers": [{"id":"p","name":"P"}], "endpoints": [{"id":"p--x","provider":"p","backend":"nope","repo_id":"p--x","name":"X","category":"c"}]}"#;
        assert!(Registry::from_json(unknown_backend, servers).is_err());

        let duplicate = r#"{"providers": [{"id":"p","name":"P"}], "endpoints": [
            {"id":"p--x","provider":"p","backend":"b","repo_id":"p--x","name":"X","category":"c"},
            {"id":"p--x","provider":"p","backend":"b","repo_id":"p--y","name":"Y","category":"c"}
        ]}"#;
        assert!(Registry::from_json(duplicate, servers).is_err());

        let bad_url = r#"{"providers": [{"id":"p","name":"P"}], "endpoints": [{"id":"p--x","provider":"p","backend":"b","repo_id":"p--x","name":"X","category":"c"}]}"#;
        assert!(Registry::from_json(bad_url, r#"{"b": "ftp://b"}"#).is_err());
    }
}
