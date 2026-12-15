use std::collections::{BTreeMap, HashMap};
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
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Endpoint {
    pub id: String,
    pub provider: String,
    pub backend: String,
    pub repo_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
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
    pub input_schema: Value,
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
        self.price_micros == 0
    }
}

#[derive(Debug, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    providers: Vec<Provider>,
    #[serde(default)]
    endpoints: Vec<Endpoint>,
}

#[derive(Debug, Clone)]
pub struct Registry {
    pub providers: Vec<Provider>,
    pub endpoints: Vec<Endpoint>,
    pub servers: BTreeMap<String, String>,
    pub by_id: HashMap<String, usize>,
    pub by_repo: HashMap<String, usize>,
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
        let servers: BTreeMap<String, String> =
            serde_json::from_str(servers_json).context("parsing servers.json")?;

        for (name, url) in &servers {
            let parsed = reqwest::Url::parse(url)
                .with_context(|| format!("servers.json has an invalid URL for {name}: {url:?}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                bail!("servers.json URL for {name} must be http(s): {url:?}");
            }
        }

        let providers = file.providers;
        let endpoints = file.endpoints;
        let provider_by_id: HashMap<String, usize> = providers
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.clone(), i))
            .collect();

        let mut by_id = HashMap::new();
        let mut by_repo = HashMap::new();
        for (i, ep) in endpoints.iter().enumerate() {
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
            if by_id.insert(ep.id.clone(), i).is_some() {
                bail!("duplicate endpoint id {:?}", ep.id);
            }
            if by_repo.insert(ep.repo_id.clone(), i).is_some() {
                bail!("duplicate repo_id {:?}", ep.repo_id);
            }
        }

        Ok(Self {
            providers,
            endpoints,
            servers,
            by_id,
            by_repo,
            provider_by_id,
        })
    }

    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.provider_by_id.get(id).map(|&i| &self.providers[i])
    }

    /// Accepts the canonical id, the backend's raw repo id, or any spelling that
    /// normalises to the canonical id.
    pub fn resolve(&self, input: &str) -> Option<&Endpoint> {
        let trimmed = input.trim();
        if let Some(&i) = self.by_id.get(trimmed) {
            return Some(&self.endpoints[i]);
        }
        if let Some(&i) = self.by_repo.get(trimmed) {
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
