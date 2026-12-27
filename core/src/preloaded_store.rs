use std::collections::HashMap;

use lol_html::{element, text, HtmlRewriter, RewriteStrSettings};
use reqwest_middleware::ClientWithMiddleware;
use serde::de::{DeserializeOwned, Error};
use serde::{Deserialize, Deserializer};

use crate::error::Result;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreloadedStore {
    #[serde(deserialize_with = "de_from_emojis")]
    custom_emoji: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct Emoji {
    name: String,
    url: Option<String>,
}

impl PreloadedStore {
    pub async fn from_client(client: &ClientWithMiddleware) -> Result<Self> {
        let body = client
            .get("https://shuiyuan.sjtu.edu.cn")
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        Self::from_html(&body)
    }

    fn from_html(body: &str) -> Result<Self> {
        let mut attribute = None;
        let mut script = String::new();
        let mut rewriter = HtmlRewriter::new(
            RewriteStrSettings {
                element_content_handlers: vec![
                    element!("#data-preloaded[data-preloaded]", |el| {
                        attribute = el.get_attribute("data-preloaded");
                        Ok(())
                    }),
                    text!("script#data-preloaded", |chunk| {
                        script.push_str(chunk.as_str());
                        Ok(())
                    }),
                ],
                ..RewriteStrSettings::default()
            }
            .into(),
            |_: &[u8]| (),
        );
        rewriter.write(body.as_bytes())?;
        rewriter.end()?;

        // Only the legacy HTML attribute is entity-escaped. Script text is JSON.
        let json = match attribute {
            Some(s) => htmlescape::decode_html(&s)
                .map_err(|_| serde_json::Error::custom("invalid data-preloaded attribute"))?,
            None if !script.trim().is_empty() => script,
            None => return Err(serde_json::Error::custom("missing #data-preloaded").into()),
        };
        Ok(serde_json::from_str(&json)?)
    }

    pub fn custom_emoji(&self, name: &str) -> Option<&str> {
        self.custom_emoji.get(name).map(String::as_str)
    }
}

fn de_from_str<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let s = String::deserialize(deserializer)?;
    let mut json_de = serde_json::Deserializer::from_str(&s);
    T::deserialize(&mut json_de).map_err(Error::custom)
}

fn de_from_emojis<'de, D>(deserializer: D) -> Result<HashMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let emojis: Vec<Emoji> = de_from_str(deserializer)?;
    Ok(emojis
        .into_iter()
        .filter_map(|e| Some((e.name, e.url?)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::PreloadedStore;

    #[test]
    fn legacy_attribute_and_json_script() {
        let data = r#"{"customEmoji":"[{\"name\":\"测试\",\"url\":\"/e.png?a=1&amp;b=2\"},{\"name\":\"removed\",\"url\":null}]"}"#;
        for html in [
            format!(
                r#"<div id="data-preloaded" data-preloaded="{}"></div>"#,
                htmlescape::encode_minimal(data)
            ),
            format!(r#"<script type="application/json" id="data-preloaded">{data}</script>"#),
        ] {
            let store = PreloadedStore::from_html(&html).unwrap();
            assert_eq!(store.custom_emoji("测试"), Some("/e.png?a=1&amp;b=2"));
            assert_eq!(store.custom_emoji("removed"), None);
        }
    }

    #[test]
    fn missing_or_invalid_preload_is_an_error() {
        for html in [
            "<html></html>",
            r#"<script id="data-preloaded">bad</script>"#,
        ] {
            assert!(PreloadedStore::from_html(html).is_err());
        }
    }
}
