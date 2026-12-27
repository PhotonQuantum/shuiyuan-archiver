use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use reqwest::header::CONTENT_TYPE;
use reqwest::Response;
use tap::{Pipe, TapFallible, TapOptional};
use tokio::sync::mpsc::Sender;
use tokio::sync::Semaphore;
use tracing::warn;

use crate::archiver::DownloadEvent;
use crate::atomic_file::AtomicFile;
use crate::client::{Client, IntoRequestBuilderWrapped, RequestBuilderExt, ResponseExt};
use crate::error;
use crate::shared_promise::{shared_promise_pair, SharedPromise};

const OPEN_FILES_LIMIT: usize = 128;

fn checked_resource(response: Response) -> error::Result<Response> {
    let response = response
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    // A login page returned after a redirect must not poison the resource cache.
    let mime = content_type(&response);
    if mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml")
    {
        return Err(error::Error::UnexpectedHtml);
    }
    Ok(response)
}

fn content_type(response: &Response) -> &str {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or_default()
        .trim()
}

pub struct DownloadManager {
    client: Client,
    downloaded_assets: Mutex<HashSet<String>>,
    downloaded_avatars: Mutex<HashMap<String, SharedPromise<PathBuf>>>,
    save_to: PathBuf,
    reporter: Sender<DownloadEvent>,
    open_files_sem: Arc<Semaphore>,
}

impl DownloadManager {
    pub fn new(client: Client, save_to: PathBuf, reporter: Sender<DownloadEvent>) -> Self {
        Self {
            client,
            save_to,
            downloaded_assets: Mutex::new(HashSet::new()),
            downloaded_avatars: Mutex::new(HashMap::new()),
            reporter,
            open_files_sem: Arc::new(Semaphore::new(OPEN_FILES_LIMIT)),
        }
    }
}

impl DownloadManager {
    pub async fn download_asset(
        &self,
        from: String,
        filename: &str,
        bypass_limit: bool,
    ) -> error::Result<()> {
        if !self.downloaded_assets.lock().unwrap().insert(from.clone()) {
            return Ok(());
        }

        self.reporter.send(DownloadEvent::ResourceTotalInc).await?;

        let save_path = self.save_to.join("resources").join(filename);

        if !save_path.exists() {
            let req = self
                .client
                .get(from)
                .into_request_builder_wrapped()
                .pipe(|req| {
                    if bypass_limit {
                        req.bypass_max_conn().bypass_throttle()
                    } else {
                        req
                    }
                });
            self.client
                .with(req, move |req| {
                    let save_path = save_path.clone();
                    let open_files_sem = self.open_files_sem.clone();
                    async move {
                        let resp = checked_resource(req.send().await?)?;

                        let _guard = open_files_sem.acquire().await.expect("semaphore closed");
                        let file = AtomicFile::new(&save_path).tap_err(|e| {
                            warn!(?save_path, ?e, "[download_asset] atomic_file_create");
                        })?;

                        resp.bytes_to_atomic_file(file).await.tap_err(|e| {
                            warn!(?save_path, ?e, "[download_asset] atomic_file_write");
                        })?;
                        Ok(())
                    }
                })
                .await?;
        }

        self.reporter
            .send(DownloadEvent::ResourceDownloadedInc)
            .await?;
        Ok(())
    }
    pub async fn download_avatar(&self, from: String, filename: &str) -> error::Result<PathBuf> {
        let relative_path = PathBuf::from("resources").join(filename);
        let save_path = self.save_to.join(&relative_path);

        #[allow(clippy::significant_drop_in_scrutinee)]
        let swear_or_promise = match self.downloaded_avatars.lock().unwrap().entry(from.clone()) {
            Entry::Occupied(e) => Err(e.get().clone()),
            Entry::Vacant(e) => {
                let (swear, promise) = shared_promise_pair();
                e.insert(promise);
                Ok(swear)
            }
        };

        match swear_or_promise {
            Ok(swear) => {
                self.reporter.send(DownloadEvent::ResourceTotalInc).await?;

                let relative_path = if save_path.is_file() {
                    relative_path
                } else if save_path.with_extension("svg").is_file() {
                    relative_path.with_extension("svg")
                } else {
                    let req = self.client.get(from);
                    self.client
                        .with(req, move |req| {
                            let mut relative_path = relative_path.clone();
                            let open_files_sem = self.open_files_sem.clone();
                            async move {
                                let resp = checked_resource(req.send().await?)?;
                                if content_type(&resp).eq_ignore_ascii_case("image/svg+xml") {
                                    relative_path.set_extension("svg");
                                }
                                let save_path = self.save_to.join(&relative_path);

                                let _guard =
                                    open_files_sem.acquire().await.expect("semaphore closed");
                                let file = AtomicFile::new(&save_path).tap_err(|e| {
                                    warn!(?save_path, ?e, "[download_avatar] atomic_file_create");
                                })?;

                                resp.bytes_to_atomic_file(file).await.tap_err(|e| {
                                    warn!(?save_path, ?e, "[download_avatar] atomic_file_write");
                                })?;
                                Ok(relative_path)
                            }
                        })
                        .await?
                };

                swear.fulfill(relative_path.clone());

                self.reporter
                    .send(DownloadEvent::ResourceDownloadedInc)
                    .await?;
                Ok(relative_path)
            }
            Err(promise) => Ok(
                promise
                    .recv()
                    .await
                    .tap_none(|| {
                        warn!("Promise not fulfilled which indicates an error in another task.");
                    })
                    .unwrap_or_default(), // error in another task will be collected so what is returned here doesn't matter
            ),
        }
    }
}
