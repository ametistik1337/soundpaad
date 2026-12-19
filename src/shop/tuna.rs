use anyhow::{Context, Result};
use serde::Deserialize;

use crate::db::models::ShopSound;

const TUNA_API_URL: &str = "https://tuna-api.voicemod.net/v1/sounds/search";

#[derive(Debug, Deserialize)]
struct TunaResponse {
    #[serde(default)]
    items: Vec<TunaItem>,
}

#[derive(Debug, Deserialize)]
struct TunaItem {
    title: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default, rename = "oggPath")]
    ogg_path: Option<String>,
    #[serde(default)]
    category: Option<String>,
}

pub struct TunaClient {
    client: reqwest::blocking::Client,
}

impl TunaClient {
    pub fn new() -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .context("Не удалось создать HTTP клиент для Voicemod Tuna")?;
        Ok(Self { client })
    }

    pub fn search(&self, query: &str, size: usize) -> Result<Vec<ShopSound>> {
        let url = format!(
            "{}?search={}&size={}&page=1",
            TUNA_API_URL,
            urlencoding::encode(query),
            size
        );
        let resp = self
            .client
            .get(&url)
            .send()
            .with_context(|| format!("Ошибка GET запроса к {}", url))?;

        if !resp.status().is_success() {
            anyhow::bail!("HTTP ошибка {} от Voicemod Tuna", resp.status());
        }

        let data: TunaResponse = resp
            .json()
            .context("Не удалось распарсить JSON от Voicemod Tuna")?;

        let mut seen_names = std::collections::HashSet::new();
        let mut seen_urls = std::collections::HashSet::new();

        let sounds = data
            .items
            .into_iter()
            .filter_map(|item| {
                let media_url = item
                    .path
                    .filter(|p| !p.is_empty())
                    .or_else(|| item.ogg_path.filter(|p| !p.is_empty()))?;
                let title = item.title.trim().to_string();
                if title.is_empty() {
                    return None;
                }
                let norm = title.to_lowercase();
                if !seen_names.insert(norm) || !seen_urls.insert(media_url.clone()) {
                    return None;
                }
                Some(ShopSound {
                    name: title,
                    url: media_url,
                    category: item.category,
                })
            })
            .collect();

        Ok(sounds)
    }

    #[allow(dead_code)]
    pub fn trending(&self, size: usize) -> Result<Vec<ShopSound>> {
        self.search("sound effect", size)
    }
}
