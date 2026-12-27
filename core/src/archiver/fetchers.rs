use std::cell::RefCell;
use std::iter;
use std::path::PathBuf;

use futures::stream::FuturesUnordered;
use futures::{stream, TryStreamExt};
use lol_html::html_content::ContentType;
use lol_html::{element, rewrite_str, RewriteStrSettings};
use once_cell::sync::Lazy;
use reqwest::Url;
use tap::TapFallible;
use tracing::{error, warn};

use crate::action_code::ACTION_CODE_MAP;
use crate::archiver::download_manager::DownloadManager;
use crate::archiver::utils;
use crate::archiver::utils::summarize;
use crate::client::Client;
use crate::error;
use crate::models::{
    Category, RespCategory, RespCooked, RespPost, RespRetort, RespTopic, TopicMeta,
};
use crate::preloaded_store::PreloadedStore;

const IMAGE_SUFFIXES: [&str; 6] = ["jpg", "jpeg", "gif", "png", "webp", "avif"];
const VIDEO_SUFFIXES: [&str; 3] = ["mp4", "mov", "avi"];

pub async fn fetch_avatar(
    download_manager: &DownloadManager,
    resp_post: &RespPost,
) -> error::Result<Option<PathBuf>> {
    let Some(template) = resp_post
        .avatar_template
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let avatar_url = template.replace("{size}", "40");
    let url = absolute_url(&avatar_url).ok_or(error::Error::InvalidAssetUrl)?;
    // Keep existing avatar cache names when they are safe as local URL segments.
    let name = url.path().rsplit('/').next().unwrap();
    let avatar_filename = if !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        format!("{}_{}", utils::calculate_hash(&avatar_url), name)
    } else {
        format!("avatar_{}", url_to_filename(&url))
    };

    download_manager
        .download_avatar(url.into(), &avatar_filename)
        .await
        .map(Some)
        .tap_err(|e| error!(post = resp_post.id, ?e, "Failed to download avatar"))
}

pub async fn fetch_emoji_from_retort(
    download_manager: &DownloadManager,
    preloaded_store: &PreloadedStore,
    r: RespRetort,
) -> error::Result<(String, usize)> {
    let path = preloaded_store
        .custom_emoji(&r.emoji)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "/images/emoji/google/{}.png",
                utils::normalize_emoji(&r.emoji)
            )
        });
    let url = absolute_url(&path).ok_or(error::Error::InvalidAssetUrl)?;
    let filename = url_to_filename(&url);
    download_manager
        .download_asset(url.into(), &filename, false)
        .await?;
    Ok((filename, r.usernames.len()))
}

fn url_to_filename(url: &Url) -> String {
    let filename = url.path().rsplit('/').next().unwrap();
    let (stem, ext) = filename.rsplit_once('.').unwrap_or((filename, ""));
    let ext =
        if !ext.is_empty() && ext.len() <= 12 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
            ext
        } else {
            "bin"
        };
    // Reuse content-addressed Discourse uploads. For other URLs, avoid both
    // basename collisions and embedding query strings in offline paths.
    if url.query().is_none() && stem.len() == 40 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("{stem}.{ext}")
    } else {
        format!("{:016x}.{ext}", utils::calculate_hash(url))
    }
}

fn absolute_url(raw: &str) -> Option<Url> {
    static BASE: Lazy<Url> = Lazy::new(|| Url::parse("https://shuiyuan.sjtu.edu.cn/").unwrap());
    let mut url = BASE.join(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

pub async fn fetch_assets_of_content(
    download_manager: &DownloadManager,
    content: &str,
    anonymous: bool,
) -> error::Result<String> {
    let ExtractAssetResult {
        urls,
        rewritten_content,
    } = extract_asset_url(content, anonymous)?;

    let futs: FuturesUnordered<_> = urls
        .into_iter()
        .map(|url| async move {
            let filename = url_to_filename(&url);
            download_manager
                .download_asset(url.into(), &filename, false)
                .await
        })
        .collect();
    futs.try_collect::<()>().await?;

    Ok(rewritten_content)
}

/// Fetch topic meta data.
///
/// # Errors
///
/// Returns error if failed to fetch topic meta or failed to fetch category names.
pub async fn fetch_topic_meta(client: &Client, topic_id: u32) -> error::Result<TopicMeta> {
    let url = format!("https://shuiyuan.sjtu.edu.cn/t/{topic_id}.json");
    let resp: RespTopic = client.send_json(client.get(url)).await?;

    let first_post = resp.post_stream.posts.first().expect("at least one post");
    let description = utils::summarize(&first_post.cooked);

    Ok(TopicMeta {
        id: topic_id,
        title: resp.title,
        description,
        categories: categories_from_id(client, resp.category_id).await?,
        tags: resp.tags,
        post_ids: resp.post_stream.stream.expect("exists"),
    })
}

/// Get category names from a leaf category id.
async fn categories_from_id(client: &Client, leaf_id: usize) -> error::Result<Vec<Category>> {
    stream::try_unfold(leaf_id, |id| async move {
        let url = format!("https://shuiyuan.sjtu.edu.cn/c/{id}/show.json");
        let resp: RespCategory = client.send_json(client.get(url)).await?;

        let yielded = resp.category.inner;
        let next = resp.category.parent_category_id;
        Ok(next.map(|id| (yielded, id)))
    })
    .try_collect()
    .await
}

/// Reveal hidden posts and convert system messages.
pub async fn fetch_special_post(client: &Client, post: RespPost) -> error::Result<RespPost> {
    if let Some((_, system_msg)) = post
        .action_code
        .as_ref()
        .and_then(|code| ACTION_CODE_MAP.iter().find(|(c, _)| c == code))
    {
        Ok(RespPost {
            cooked: format!("<p>系统消息：{system_msg}</p>"),
            ..post
        })
    } else if post.cooked_hidden {
        let url = format!("https://shuiyuan.sjtu.edu.cn/posts/{}/cooked.json", post.id);
        let resp: RespCooked = client.send_json(client.get(url)).await?;
        Ok(RespPost {
            cooked: format!(r#"<p style="color: gray">被折叠的内容</p>{}"#, resp.cooked),
            ..post
        })
    } else {
        Ok(post)
    }
}

pub fn reify_vote(post: RespPost) -> error::Result<RespPost> {
    if post.polls.is_empty() {
        return Ok(post);
    }

    let rewrites = post.polls.iter().flat_map(|poll| {
        iter::once(element!(
            format!(
                r#"div.poll[data-poll-name="{}"] span.info-number"#,
                poll.name
            ),
            |el| {
                el.set_inner_content(&poll.voters.to_string(), ContentType::Text);
                Ok(())
            }
        ))
        .chain(poll.options.iter().map(|option| {
            element!(
                format!(
                    r#"div.poll[data-poll-name="{}"] li[data-poll-option-id="{}"]"#,
                    poll.name, option.id
                ),
                |el| {
                    if let Some(votes) = option.votes {
                        el.append(&format!(" - {votes} 票"), ContentType::Text);
                        return Ok(());
                    }
                    let title = summarize(&option.html);
                    warn!(
                        "No vote count for option {} available. \
                    Please check if results are protected (e.g. display on vote).",
                        title.trim()
                    );
                    Ok(())
                }
            )
        }))
    });

    let cooked = lol_html::rewrite_str(
        &post.cooked,
        RewriteStrSettings {
            element_content_handlers: rewrites.collect(),
            ..RewriteStrSettings::default()
        },
    )?;
    Ok(RespPost { cooked, ..post })
}

fn rewrite_srcset(attr: &str, mut rewrite: impl FnMut(&str) -> Option<String>) -> Option<String> {
    let candidates = attr
        .split(',')
        .map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            let (url, descriptor) =
                part.split_at(part.find(char::is_whitespace).unwrap_or(part.len()));
            Some(format!("{}{descriptor}", rewrite(url)?))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(candidates.join(", "))
}

fn media_url(raw: &str, attachment: bool) -> Option<Url> {
    let decoded = htmlescape::decode_html(raw).unwrap_or_else(|_| raw.to_owned());
    let url = absolute_url(&decoded)?;
    let path = url.path();
    let supported = if attachment {
        matches!(
            url.host_str(),
            Some("shuiyuan.sjtu.edu.cn" | "shuiyuan.s3.jcloud.sjtu.edu.cn")
        ) && ["/uploads/", "/secure-uploads/", "/original/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
    } else {
        let (_, ext) = path.rsplit_once('.')?;
        VIDEO_SUFFIXES
            .iter()
            .chain(IMAGE_SUFFIXES.iter())
            .any(|s| ext.eq_ignore_ascii_case(s))
    };
    supported.then_some(url)
}

struct ExtractAssetResult {
    urls: Vec<Url>,
    rewritten_content: String,
}

fn extract_asset_url(content: &str, anonymous: bool) -> error::Result<ExtractAssetResult> {
    let urls = RefCell::new(vec![]);
    let a_rule = element!("a.lightbox[href], a.attachment[href]", |el| {
        let attachment = el
            .get_attribute("class")
            .unwrap_or_default()
            .split_ascii_whitespace()
            .any(|class| class == "attachment");
        if let Some(url) = el
            .get_attribute("href")
            .and_then(|s| media_url(&s, attachment))
        {
            el.set_attribute("href", &format!("resources/{}", url_to_filename(&url)))?;
            urls.borrow_mut().push(url);
        }
        Ok(())
    });

    let img_rule = element!("img, source, video", |el| {
        if anonymous
            && el
                .get_attribute("class")
                .unwrap_or_default()
                .split_ascii_whitespace()
                .any(|class| class == "avatar")
        {
            el.remove();
            return Ok(());
        }
        if let Some(url) = el.get_attribute("src").and_then(|s| media_url(&s, false)) {
            el.set_attribute("src", &format!("resources/{}", url_to_filename(&url)))?;
            urls.borrow_mut().push(url);
        }
        if let Some(srcset) = el.get_attribute("srcset") {
            let mut images = vec![];
            if let Some(srcset) = rewrite_srcset(&srcset, |raw| {
                let url = media_url(raw, false)?;
                let path = format!("resources/{}", url_to_filename(&url));
                images.push(url);
                Some(path)
            }) {
                el.set_attribute("srcset", &srcset)?;
                urls.borrow_mut().extend(images);
            }
        }
        Ok(())
    });

    let rewritten_content = rewrite_str(
        content,
        RewriteStrSettings {
            element_content_handlers: vec![a_rule, img_rule],
            ..RewriteStrSettings::default()
        },
    )?;
    Ok(ExtractAssetResult {
        urls: urls.into_inner(),
        rewritten_content,
    })
}

#[cfg(test)]
mod tests {
    use super::{absolute_url, extract_asset_url, rewrite_srcset, url_to_filename};

    #[test]
    fn offline_links_and_srcset() {
        let result = extract_asset_url(
            r#"<a class="lightbox" href="//cdn.example.org/full.png">
                <img src="/small.png" srcset="/small.png, /full.webp 2x"></a>
                <a class="attachment" href="/uploads/default/资料.pdf">资料</a>
                <a href="/t/42">普通链接</a><a href="https://example.org/x.jpg">外链</a>
                <a class="attachment" href="https://example.org/original/doc.pdf">外部文件</a>"#,
            false,
        )
        .unwrap();
        assert_eq!(result.urls.len(), 5);
        for url in &result.urls {
            assert!(result
                .rewritten_content
                .contains(&format!("resources/{}", url_to_filename(url))));
        }
        assert!(result.rewritten_content.contains(", resources/"));
        assert!(result.rewritten_content.contains(".webp 2x"));
        assert!(result.rewritten_content.contains(r#"href="/t/42""#));
        assert!(result
            .rewritten_content
            .contains("https://example.org/x.jpg"));
        assert!(result
            .rewritten_content
            .contains("https://example.org/original/doc.pdf"));
        assert!(result.rewritten_content.contains(r#".pdf">资料"#));
    }

    #[test]
    fn queries_and_filenames() {
        let result = extract_asset_url(
            r#"<img src="/a/x.png?a=1&amp;b=2"><img src="/b/x.png"><img src="/a/x.png?a=2">"#,
            false,
        )
        .unwrap();
        assert_eq!(result.urls[0].query(), Some("a=1&b=2"));
        let names: std::collections::HashSet<_> = result.urls.iter().map(url_to_filename).collect();
        assert_eq!(names.len(), 3);
        assert!(!result.rewritten_content.contains("a="));
    }

    #[test]
    fn ignore_unusable_candidates_and_remove_only_avatars_when_anonymous() {
        assert!(rewrite_srcset("a.png,   , b.png 2x", |s| Some(s.to_owned())).is_none());
        let result = extract_asset_url(
            r#"<img src="/ok.png"><img class="avatar other" src="/private.png"><img srcset="/unused.png 1x, data:image/png;base64,AB 2x">"#, true,
        ).unwrap();
        assert_eq!(result.urls.len(), 1);
        assert!(!result.rewritten_content.contains("private.png"));
        assert!(result.rewritten_content.contains("data:image/png"));
    }

    #[test]
    fn resolve_avatar_and_asset_urls() {
        for (input, expected) in [
            ("/avatar.png", "https://shuiyuan.sjtu.edu.cn/avatar.png"),
            ("//cdn.example.org/a.png", "https://cdn.example.org/a.png"),
            (
                "https://cdn.example.org/a.png",
                "https://cdn.example.org/a.png",
            ),
        ] {
            assert_eq!(absolute_url(input).unwrap().as_str(), expected);
        }
        assert!(absolute_url("data:image/png;base64,AA==").is_none());
    }
}
