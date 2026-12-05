//! Other spellings of Japanese and Chinese artist names, from Wikidata (for
//! well-known artists, many names per request) and VocaDB (for Vocaloid,
//! utaite and doujin artists, one name per request). They make names such as
//! 米津玄師 or 可不 searchable as "Kenshi Yonezu" or "KAFU".
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};
use url::Url;

/// How many names one Wikidata query asks about.
pub const WIKIDATA_BATCH: usize = 40;
/// At most this many spellings are kept from VocaDB for one name.
const VOCADB_SPELLINGS: usize = 12;

pub struct NameLookup {
    pub(crate) http: reqwest::Client,
    pub(crate) wikidata: Url,
    pub(crate) vocadb: Url,
    /// The pause before each request after the first, to go easy on both services.
    pub(crate) interval: Duration,
    pub(crate) started: bool,
}

#[derive(Deserialize)]
struct SparqlResults {
    results: SparqlBindings,
}
#[derive(Deserialize)]
struct SparqlBindings {
    bindings: Vec<HashMap<String, SparqlValue>>,
}
#[derive(Deserialize)]
struct SparqlValue {
    value: String,
}

#[derive(Deserialize)]
struct VocaDbPage {
    items: Vec<VocaDbArtist>,
}
#[derive(Deserialize)]
struct VocaDbArtist {
    #[serde(default)]
    name: String,
    #[serde(default)]
    names: Vec<VocaDbName>,
}
#[derive(Deserialize)]
struct VocaDbName {
    value: String,
}

/// A SPARQL string literal.
fn literal(name: &str) -> String {
    let escaped = name
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ");
    format!("\"{escaped}\"")
}

impl NameLookup {
    async fn pace(&mut self) {
        if self.started {
            tokio::time::sleep(self.interval).await;
        }
        self.started = true;
    }

    /// The music artists Wikidata knows by each name in Japanese or Chinese,
    /// and their labels in English, Japanese and Chinese and kana readings.
    /// Names Wikidata doesn't know are left out.
    pub async fn wikidata(&mut self, names: &[String]) -> Result<HashMap<String, Vec<String>>> {
        self.pace().await;
        let values = names
            .iter()
            .flat_map(|name| {
                let name = literal(name);
                [format!("{name}@ja"), format!("{name}@zh")]
            })
            .collect::<Vec<_>>()
            .join(" ");
        // wdt:P434 (a MusicBrainz artist ID) keeps it to musicians; P1814 is
        // the name in kana.
        let query = format!(
            "SELECT ?name ?label ?kana WHERE {{ VALUES ?name {{ {values} }} \
             ?item rdfs:label ?name ; wdt:P434 [] . \
             OPTIONAL {{ ?item rdfs:label ?label FILTER(LANG(?label) IN (\"en\", \"ja\", \"zh\", \"zh-hans\", \"zh-hant\")) }} \
             OPTIONAL {{ ?item wdt:P1814 ?kana }} }}"
        );
        let response = self
            .http
            .post(self.wikidata.join("sparql")?)
            .header("Accept", "application/sparql-results+json")
            .form(&[("query", query)])
            .send()
            .await
            .context("Wikidata didn't answer")?;
        if !response.status().is_success() {
            bail!("Wikidata answered {}", response.status());
        }
        let results: SparqlResults = response.json().await.context("Wikidata's answer")?;
        let mut found: HashMap<String, Vec<String>> = HashMap::new();
        for binding in results.results.bindings {
            let Some(name) = binding.get("name") else {
                continue;
            };
            let spellings = found.entry(name.value.clone()).or_default();
            for key in ["label", "kana"] {
                if let Some(spelling) = binding.get(key)
                    && spelling.value != name.value
                    && !spellings.contains(&spelling.value)
                {
                    spellings.push(spelling.value.clone());
                }
            }
        }
        found.retain(|_, spellings| !spellings.is_empty());
        Ok(found)
    }

    /// The other names VocaDB lists for the artist named exactly `name`;
    /// empty when it has none.
    pub async fn vocadb(&mut self, name: &str) -> Result<Vec<String>> {
        self.pace().await;
        let mut url = self.vocadb.join("api/artists")?;
        url.query_pairs_mut()
            .append_pair("query", name)
            .append_pair("nameMatchMode", "Exact")
            .append_pair("fields", "Names")
            .append_pair("maxResults", "3");
        let response = self
            .http
            .get(url)
            .send()
            .await
            .context("VocaDB didn't answer")?;
        if !response.status().is_success() {
            bail!("VocaDB answered {}", response.status());
        }
        let page: VocaDbPage = response.json().await.context("VocaDB's answer")?;
        let mut spellings: Vec<String> = Vec::new();
        for artist in page.items {
            for spelling in
                std::iter::once(artist.name).chain(artist.names.into_iter().map(|n| n.value))
            {
                let spelling = spelling.trim().to_string();
                if !spelling.is_empty() && spelling != name && !spellings.contains(&spelling) {
                    spellings.push(spelling);
                }
            }
        }
        spellings.truncate(VOCADB_SPELLINGS);
        Ok(spellings)
    }
}

impl NameLookup {
    /// Looks up each name, Wikidata first and VocaDB for the names it
    /// doesn't know, handing results to `found` as they come: an empty list
    /// means neither knows the name. Stops at the first failure, after
    /// handing over what it has; names it didn't answer are left to a later
    /// lookup.
    pub async fn look_up(
        &mut self,
        names: &[String],
        mut found: impl FnMut(Vec<(String, Vec<String>)>),
    ) -> Result<()> {
        for batch in names.chunks(WIKIDATA_BATCH) {
            let mut known = self.wikidata(batch).await?;
            let hits: Vec<_> = batch
                .iter()
                .filter_map(|name| Some((name.clone(), known.remove(name)?)))
                .collect();
            let misses: Vec<_> = batch
                .iter()
                .filter(|name| !hits.iter().any(|(hit, _)| hit == *name))
                .collect();
            if !hits.is_empty() {
                found(hits);
            }
            let mut answered = Vec::new();
            for name in misses {
                match self.vocadb(name).await {
                    Ok(spellings) => answered.push((name.clone(), spellings)),
                    Err(error) => {
                        if !answered.is_empty() {
                            found(answered);
                        }
                        return Err(error);
                    }
                }
                if answered.len() >= 10 {
                    found(std::mem::take(&mut answered));
                }
            }
            if !answered.is_empty() {
                found(answered);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_are_quoted_as_sparql_literals() {
        assert_eq!(super::literal(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }
}
