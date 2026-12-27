//! Well this file is really a mess. Good luck if you try to modify it.

use std::fs;
use std::fs::File;
use std::future::Future;
use std::path::Path;

use futures::stream::FuturesOrdered;
use futures::TryStreamExt;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::Serialize;
use tokio::sync::mpsc::Sender;
use typeshare::typeshare;

pub use fetchers::fetch_topic_meta;

use crate::archiver::download_manager::DownloadManager;
use crate::archiver::template::HANDLEBARS;
use crate::client::{Client, RequestBuilderExt, MAX_CONN, MAX_THROTTLE_WEIGHT};
use crate::error::{Error, Result};
pub use crate::models::{Category, TopicMeta};
use crate::models::{Params, Post, RespPost, RespPosts, Topic};
use crate::preloaded_store::PreloadedStore;

mod anonymous;
mod download_manager;
mod fetchers;
mod template;
mod utils;

// Keep the encoded post_ids[] query well below common 8 KiB request-line limits.
const FETCH_PAGE_SIZE: usize = 100;
const EXPORT_PAGE_SIZE: usize = 20;

/// Download events.
#[typeshare]
#[derive(Debug, Copy, Clone, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "kebab-case")]
pub enum DownloadEvent {
    /// Total post chunks to download. It's determined once metadata is fetched.
    PostChunksTotal(u32),
    /// A post chunk is downloaded.
    PostChunksDownloadedInc,
    /// A new resource has been discovered. Total count of resources to download is not known
    /// because of incremental fetching.
    ResourceTotalInc,
    /// A resource is downloaded.
    ResourceDownloadedInc,
}

/// Archive given topic into directory.
///
/// # Arguments
///
/// * `topic_id` - The topic id to archive.
/// * `save_to_base` - The base directory to save the archive to.
/// * `anonymous` - Whether to anonymize usernames.
/// * `reporter` - The sender to send download events to.
///
/// # Errors
///
/// There are many possible errors. See the `Error` enum for details.
pub async fn archive(
    client: &Client,
    topic_meta: TopicMeta,
    save_to: &Path,
    anonymous: bool,
    reporter: Sender<DownloadEvent>,
) -> Result<()> {
    // Fetch preload emojis.
    let preloaded_store = PreloadedStore::from_client(client).await?;

    // 1. Create directories and extract resources.
    fs::create_dir_all(save_to.join("resources"))?;
    template::extract_resources(save_to.join("resources"))?;

    // 2. Fetch all posts and download assets.
    let download_manager =
        DownloadManager::new(client.clone(), save_to.to_path_buf(), reporter.clone());
    let mut posts = archive_resp_posts(
        client,
        &download_manager,
        &preloaded_store,
        anonymous,
        &topic_meta,
        reporter,
    )
    .await?;

    // 3. If anonymous mode enabled, mask all usernames.
    if anonymous {
        let fake_name_map = anonymous::collect_anonymous_names(&posts);
        for post in &mut posts {
            post.name = String::new();
            post.username = fake_name_map
                .get(&post.username)
                .expect("collected")
                .clone();
            post.avatar = None;
            post.content = anonymous::mask_username_in_cooked(&fake_name_map, post.content.clone());
        }
    }

    // 4. Write posts to files.
    posts
        .chunks(EXPORT_PAGE_SIZE)
        .enumerate()
        .try_for_each(move |(page, group)| {
            write_page(topic_meta.clone(), page + 1, group, save_to)
        })?;

    Ok(())
}

fn write_page(meta: TopicMeta, page: usize, posts: &[Post], save_to: &Path) -> Result<()> {
    let post_count = meta.post_ids.len();
    let total_pages = utils::ceil_div(post_count, EXPORT_PAGE_SIZE);
    let last_page = page == total_pages;
    let topic = Topic {
        id: meta.id,
        title: meta.title,
        description: meta.description,
        categories: meta.categories,
        tags: meta.tags,
        posts,
        page,
        total_pages,
        prev_page: match page {
            1 => None,
            2 => Some(String::from("index")),
            _ => Some(format!("{}", page - 1)),
        },
        next_page: if last_page { None } else { Some(page + 1) },
    };
    let params = Params::from(topic);
    let filename = if page == 1 {
        String::from("index.html")
    } else {
        format!("{page}.html")
    };
    let output = File::create(save_to.join(filename))?;
    Ok(HANDLEBARS.render_to_write("index", &params, output)?)
}

async fn archive_resp_posts(
    client: &Client,
    download_manager: &DownloadManager,
    preloaded_store: &PreloadedStore,
    anonymous: bool,
    topic_meta: &TopicMeta,
    reporter: Sender<DownloadEvent>,
) -> Result<Vec<Post>> {
    let topic_id = topic_meta.id;
    let url = format!("https://shuiyuan.sjtu.edu.cn/t/{topic_id}/posts.json");
    let posts = fetch_post_chunks(&topic_meta.post_ids, &reporter, |ids| {
        let query: Vec<_> = ids.iter().map(|i| ("post_ids[]", i)).collect();
        let req = client
            .get(&url)
            .query(&query)
            .with_conn_weight(MAX_CONN as u32)
            .with_throttle_weight(MAX_THROTTLE_WEIGHT);
        client.send_json(req)
    })
    .await?;

    // Resource progress starts only after the last post batch has completed.
    let futs: FuturesOrdered<_> = posts
        .into_iter()
        .map(|post| process_resp_post(client, download_manager, preloaded_store, anonymous, post))
        .collect();
    futs.try_collect().await
}

async fn fetch_post_chunks<'a, F>(
    post_ids: &'a [u32],
    reporter: &Sender<DownloadEvent>,
    fetch: impl Fn(&'a [u32]) -> F,
) -> Result<Vec<RespPost>>
where
    F: Future<Output = Result<RespPosts>>,
{
    if post_ids.is_empty() {
        return Err(Error::IncompletePostStream);
    }
    let chunks = post_ids.chunks(FETCH_PAGE_SIZE);
    reporter
        .send(DownloadEvent::PostChunksTotal(chunks.len() as u32))
        .await?;

    // Each request already takes all connection permits. Waiting here instead of
    // inside an ordered queue lets an error in any batch return immediately.
    let mut posts = Vec::with_capacity(post_ids.len());
    for ids in chunks {
        let batch = fetch(ids).await?.post_stream.posts;
        if batch.iter().map(|p| p.id).ne(ids.iter().copied()) {
            return Err(Error::IncompletePostStream);
        }
        posts.extend(batch);
        reporter
            .send(DownloadEvent::PostChunksDownloadedInc)
            .await?;
    }
    Ok(posts)
}

async fn process_resp_post(
    client: &Client,
    download_manager: &DownloadManager,
    preloaded_store: &PreloadedStore,
    anonymous: bool,
    resp_post: RespPost,
) -> Result<Post> {
    static RE_AVATAR: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<img .* class="avatar">"#).unwrap());

    let resp_post = fetchers::fetch_special_post(client, resp_post).await?;
    let resp_post = fetchers::reify_vote(resp_post)?;
    let cooked =
        fetchers::fetch_assets_of_content(download_manager, &resp_post.cooked, anonymous).await?;
    let (cooked, avatar) = if anonymous {
        (RE_AVATAR.replace_all(&cooked, "").to_string(), None)
    } else {
        (
            cooked,
            Some(fetchers::fetch_avatar(download_manager, &resp_post).await?),
        )
    };
    let likes = likes_of_resp_post(&resp_post);
    let futs: FuturesOrdered<_> = resp_post
        .retorts
        .into_iter()
        .map(|r| fetchers::fetch_emoji_from_retort(download_manager, preloaded_store, r))
        .collect();
    let emojis = futs.try_collect().await?;

    Ok(Post {
        name: resp_post.name,
        number: resp_post.post_number,
        username: resp_post.username,
        created_at: resp_post.created_at.to_string(),
        created_at_display: utils::datetime_to_display(&resp_post.created_at),
        content: cooked,
        likes,
        reply_to: resp_post.reply_to_post_number,
        emojis,
        avatar,
    })
}

fn likes_of_resp_post(resp_post: &RespPost) -> usize {
    resp_post
        .actions_summary
        .iter()
        .filter(|a| a.id == 2)
        .find_map(|a| a.count)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{from_value, json};
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    use super::{fetch_post_chunks, DownloadEvent, Error, RespPosts, FETCH_PAGE_SIZE};

    fn response(ids: &[u32]) -> RespPosts {
        let posts: Vec<_> = ids
            .iter()
            .map(|id| {
                json!({
                    "id": id, "post_number": id, "name": "", "username": "example",
                    "created_at": "2023-01-01T00:00:00Z", "cooked": "<p>test</p>",
                    "avatar_template": "/example/{size}.png", "actions_summary": [], "retorts": []
                })
            })
            .collect();
        from_value(json!({"post_stream":{"posts": posts}})).unwrap()
    }

    #[tokio::test]
    async fn later_batch_failure_returns_without_waiting_for_resources() {
        let (tx, mut rx) = mpsc::channel(4);
        let ids: Vec<_> = (1..=FETCH_PAGE_SIZE as u32 + 1).collect();
        let fetch = fetch_post_chunks(&ids, &tx, |chunk| async move {
            if chunk.len() == 1 {
                return Err(Error::StreamStuck);
            }
            Ok(response(chunk))
        });
        let result = timeout(Duration::from_secs(2), fetch).await.unwrap();
        assert!(matches!(result, Err(Error::StreamStuck)));
        assert!(matches!(
            rx.try_recv(),
            Ok(DownloadEvent::PostChunksTotal(2))
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(DownloadEvent::PostChunksDownloadedInc)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn require_the_requested_visible_posts_in_order() {
        for returned in [vec![1], vec![1, 1], vec![3, 1], vec![1, 2]] {
            let (tx, _rx) = mpsc::channel(2);
            let result =
                fetch_post_chunks(&[1, 3], &tx, |_| async { Ok(response(&returned)) }).await;
            assert!(matches!(result, Err(Error::IncompletePostStream)));
        }
        let (tx, _rx) = mpsc::channel(2);
        let posts = fetch_post_chunks(&[1, 3], &tx, |ids| async move { Ok(response(ids)) })
            .await
            .unwrap();
        assert_eq!(posts.len(), 2);
    }
}
