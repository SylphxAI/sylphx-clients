//! Plan by content hash, send missing content once, then seal before admission.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{stream, StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sylphx::{
    runtime::{path_param, HttpRequest},
    Client,
};

use crate::Failure;

#[derive(Default)]
struct Manifest {
    files: BTreeMap<String, Value>,
    blobs: BTreeMap<String, PathBuf>,
}

fn scan(root: &Path) -> Result<Manifest, Failure> {
    if !root.is_dir() {
        return Err(Failure::Usage(format!(
            "{}: not a directory or does not exist",
            root.display()
        )));
    }
    let mut pending = vec![(root.to_owned(), String::new())];
    let mut manifest = Manifest::default();
    while let Some((dir, prefix)) = pending.pop() {
        let error = |e| format!("{}: {e}", dir.display());
        for entry in fs::read_dir(&dir).map_err(error)? {
            let entry = entry.map_err(error)?;
            let path = entry.path();
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| Failure::Usage(format!("non-UTF-8 path: {}", path.display())))?;
            if name.contains('\\') {
                return Err(Failure::Usage(format!(
                    "invalid static path: {}",
                    path.display()
                )));
            }
            let relative = format!("{prefix}{name}");
            let kind = entry.file_type().map_err(error)?;
            if kind.is_dir() {
                pending.push((path, format!("{relative}/")));
            } else if kind.is_file() {
                let mut file = fs::File::open(&path).map_err(error)?;
                let mut hash = Sha256::new();
                let size = std::io::copy(&mut file, &mut hash).map_err(error)?;
                let sha256 = format!("{:x}", hash.finalize());
                manifest.files.insert(
                    relative.clone(),
                    json!({"path":relative,"sha256":sha256,"size":size}),
                );
                manifest.blobs.insert(sha256, path);
            } else {
                return Err(Failure::Usage(format!(
                    "{}: symlinks and special files cannot be uploaded",
                    path.display()
                )));
            }
        }
    }
    if manifest.files.is_empty() {
        return Err(Failure::Usage(format!(
            "{}: no files to upload",
            root.display()
        )));
    }
    Ok(manifest)
}

#[derive(Deserialize)]
struct Plan {
    uid: String,
    #[serde(default)]
    missing_hashes: BTreeSet<String>,
}
#[derive(Deserialize)]
struct Blob {
    sha256: String,
}
#[derive(Deserialize)]
struct Seal {
    static_manifest_digest: String,
}

async fn post<T: serde::de::DeserializeOwned>(
    client: &Client<impl sylphx::Transport>,
    env: &str,
    action: &str,
    body: Value,
) -> Result<T, Failure> {
    let parent = path_param(env, "orgs/*/projects/*/envs/*", "parent")?;
    Ok(client
        .call(HttpRequest {
            method: "POST",
            path: format!("/v1/{parent}/static_uploads:{action}"),
            query: vec![],
            body: Some(body),
            mutation: true,
            origin: None,
            effect_ids: false,
        })
        .await?)
}

pub(super) async fn upload(
    client: &Client<impl sylphx::Transport>,
    env: &str,
    root: &Path,
) -> Result<String, Failure> {
    let Manifest { files, blobs } = scan(root)?;
    let plan: Plan = post(
        client,
        env,
        "planStaticUpload",
        json!({"files":files.into_values().collect::<Vec<_>>()}),
    )
    .await?;
    let id = &plan.uid;
    if id.is_empty()
        || plan
            .missing_hashes
            .iter()
            .any(|key| !blobs.contains_key(key))
    {
        return Err(Failure::Refused("invalid static upload plan".into()));
    }
    stream::iter(plan.missing_hashes)
        .map(|sha256| {
            let path = &blobs[&sha256];
            async move {
                let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
                if format!("{:x}", Sha256::digest(&data)) != sha256 {
                    return Err(Failure::Refused(format!(
                        "{} changed during upload",
                        path.display()
                    )));
                }
                let blob: Blob = post(
                    client,
                    env,
                    "uploadStaticBlob",
                    json!({"upload_id":id,"sha256":sha256,"content_base64":STANDARD.encode(data)}),
                )
                .await?;
                if blob.sha256 != sha256 {
                    return Err(Failure::Refused("static blob digest mismatch".into()));
                }
                Ok(())
            }
        })
        .buffer_unordered(4)
        .try_collect::<Vec<_>>()
        .await?;
    let seal: Seal = post(client, env, "sealStaticUpload", json!({"upload_id":id})).await?;
    if seal.static_manifest_digest.is_empty() {
        return Err(Failure::Refused("missing static manifest digest".into()));
    }
    Ok(seal.static_manifest_digest)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn omitted_missing_hashes_seals_without_uploading_blobs() {
        const ENV: &str = "orgs/org_a/projects/prj_a/envs/env_a";
        struct Deduped;
        impl sylphx::Transport for Deduped {
            async fn send(&self, req: HttpRequest) -> Result<sylphx::HttpResponse, sylphx::Error> {
                let body = match req.path.rsplit_once(':').unwrap().1 {
                    "planStaticUpload" => {
                        assert_eq!(req.body.unwrap()["files"].as_array().unwrap().len(), 1);
                        // ProtoJSON omits empty repeated fields.
                        json!({"name":format!("{ENV}/static_uploads/up_a"),"uid":"up_a"})
                    }
                    "sealStaticUpload" => {
                        assert_eq!(req.body, Some(json!({"upload_id":"up_a"})));
                        json!({"static_manifest_digest":"sealed"})
                    }
                    action => panic!("unexpected request: {action}"),
                };
                Ok(sylphx::HttpResponse {
                    status: 200,
                    request_id: None,
                    body: serde_json::to_vec(&body).unwrap(),
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), b"ok").unwrap();
        let digest = upload(&Client::new(Deduped), ENV, dir.path())
            .await
            .unwrap();
        assert_eq!(digest, "sealed");
    }

    #[test]
    fn rejects_missing_empty_and_non_directory_sources() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        assert!(scan(&file).is_err());
        assert!(scan(dir.path()).is_err());
        fs::write(&file, b"ok").unwrap();
        assert!(scan(&file).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn never_follows_an_escaping_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        assert!(scan(dir.path()).is_err());
    }
}
