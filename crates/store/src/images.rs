//! Image bytes of user messages, scoped by agent (agent-image-input D4).

use std::collections::HashMap;

use crate::agents::AgentStore;
use crate::{Result, now};

/// An image to store for the agent.
#[derive(Clone, PartialEq, Eq)]
pub struct NewImage<'a> {
    /// Lowercase hex SHA-256 of `data`.
    pub sha256: &'a str,
    pub media_type: &'a str,
    pub width: u32,
    pub height: u32,
    pub data: &'a [u8],
}

/// A stored image.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredImage {
    pub media_type: String,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for StoredImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredImage")
            .field("media_type", &self.media_type)
            .field("bytes", &self.data.len())
            .finish()
    }
}

impl AgentStore {
    /// Stores `image` for this agent; an image with the same `sha256` that
    /// is already stored is kept unchanged.
    pub async fn put_image(&self, image: &NewImage<'_>) -> Result<()> {
        sqlx::query(
            "INSERT INTO message_images
                (tenant_id, agent_key, sha256, media_type, width, height, data, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (tenant_id, agent_key, sha256) DO NOTHING",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(image.sha256)
        .bind(image.media_type)
        .bind(i64::from(image.width))
        .bind(i64::from(image.height))
        .bind(image.data)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// This agent's stored images among `sha256s`, by sha256. Unknown ids
    /// (and other agents' images) are simply absent from the result.
    pub async fn get_images(&self, sha256s: &[String]) -> Result<HashMap<String, StoredImage>> {
        let mut out = HashMap::new();
        for sha in sha256s {
            if out.contains_key(sha) {
                continue;
            }
            let row = sqlx::query_as::<_, (String, Vec<u8>)>(
                "SELECT media_type, data FROM message_images
                 WHERE tenant_id = ? AND agent_key = ? AND sha256 = ?",
            )
            .bind(&self.tid)
            .bind(&self.akey)
            .bind(sha)
            .fetch_optional(&self.pool)
            .await?;
            if let Some((media_type, data)) = row {
                out.insert(sha.clone(), StoredImage { media_type, data });
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util;

    fn image<'a>(sha: &'a str, data: &'a [u8]) -> NewImage<'a> {
        NewImage {
            sha256: sha,
            media_type: "image/png",
            width: 2,
            height: 3,
            data,
        }
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    async fn count(store: &crate::Store) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM message_images")
            .fetch_one(store.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn put_same_sha_twice_is_a_noop() {
        let (store, a) = test_util::agent("a").await;
        a.put_image(&image("s1", b"first")).await.unwrap();
        // Same sha256 again (even with other bytes / media type): kept as is.
        a.put_image(&NewImage {
            media_type: "image/jpeg",
            ..image("s1", b"second")
        })
        .await
        .unwrap();
        assert_eq!(count(&store).await, 1);
        let got = a.get_images(&ids(&["s1"])).await.unwrap();
        assert_eq!(
            got["s1"],
            StoredImage {
                media_type: "image/png".into(),
                data: b"first".to_vec(),
            }
        );
    }

    #[tokio::test]
    async fn unknown_ids_are_absent() {
        let (_store, a) = test_util::agent("a").await;
        assert!(a.get_images(&ids(&["nope"])).await.unwrap().is_empty());
        assert!(a.get_images(&[]).await.unwrap().is_empty());
        a.put_image(&image("s1", b"x")).await.unwrap();
        let got = a.get_images(&ids(&["s1", "nope", "s1"])).await.unwrap();
        assert_eq!(got.len(), 1);
        assert!(got.contains_key("s1"));
        assert!(!got.contains_key("nope"));
    }

    #[tokio::test]
    async fn images_are_scoped_by_agent_and_tenant() {
        let (store, a) = test_util::agent("a").await;
        let tenant_a = store.tenant(a.tenant_id());
        let sibling = tenant_a
            .create_agent(test_util::definition("other"))
            .await
            .unwrap();
        let sibling = tenant_a.agent(sibling.key).await.unwrap();

        let tb = store
            .operator()
            .create_tenant("t2", "owner2")
            .await
            .unwrap();
        let tenant_b = store.tenant(tb.id);
        let b = tenant_b
            .create_agent(test_util::definition("a"))
            .await
            .unwrap();
        let b = tenant_b.agent(b.key).await.unwrap();

        // Only agent `a` stored s1: neither its sibling nor tenant B see it.
        a.put_image(&image("s1", b"a-bytes")).await.unwrap();
        assert_eq!(a.get_images(&ids(&["s1"])).await.unwrap().len(), 1);
        assert!(sibling.get_images(&ids(&["s1"])).await.unwrap().is_empty());
        assert!(b.get_images(&ids(&["s1"])).await.unwrap().is_empty());

        // The same sha256 stored by B is an independent row.
        b.put_image(&NewImage {
            media_type: "image/jpeg",
            ..image("s1", b"b-bytes")
        })
        .await
        .unwrap();
        assert_eq!(count(&store).await, 2);
        assert_eq!(
            a.get_images(&ids(&["s1"])).await.unwrap()["s1"].data,
            b"a-bytes"
        );
        let got_b = b.get_images(&ids(&["s1"])).await.unwrap();
        assert_eq!(got_b["s1"].data, b"b-bytes");
        assert_eq!(got_b["s1"].media_type, "image/jpeg");

        // Deleting tenant A's agent removes its rows; B's image remains.
        assert!(tenant_a.delete_agent(a.key()).await.unwrap());
        let left: Vec<(String, String)> =
            sqlx::query_as("SELECT tenant_id, agent_key FROM message_images")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(left, vec![(tb.id.to_string(), b.key().to_string())]);
        assert_eq!(
            b.get_images(&ids(&["s1"])).await.unwrap()["s1"].data,
            b"b-bytes"
        );
    }
}
