use super::*;

/// Maximum number of owner descriptors returned by a Hashtree BUD-02 list page.
pub const OWNER_LIST_PAGE_SIZE: usize = 1000;
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
struct OwnedBlob {
    sha256: String,
    uploaded: u64,
}

#[derive(Deserialize)]
struct OwnerCheckResponse {
    count: usize,
    owned: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerUploadPlan {
    /// Writer supports `POST /list/<pubkey>/check`, which positively checks both
    /// ownership and local durability in O(requested) time without timestamp
    /// pagination windows.
    BatchChecked { unconfirmed: HashSet<[u8; 32]> },
    /// Writer only supports standard BUD-02 `GET /list/<pubkey>` pagination.
    PagedList {
        unconfirmed: HashSet<[u8; 32]>,
        occupied_in_latest_second: usize,
    },
}

impl BlossomClient {
    /// The public key used for signed Blossom requests.
    pub fn signer_public_key(&self) -> PublicKey {
        self.keys.public_key()
    }

    /// Batch-check positive ownership (and local presence) via Hashtree's
    /// `POST /list/<pubkey>/check` extension. Returns `Ok(None)` when the
    /// server does not implement the extension so callers can fall back to
    /// standard BUD-02 `GET /list/<pubkey>`.
    pub async fn check_owned_hashes_on_server(
        &self,
        server: &str,
        requested: &HashSet<[u8; 32]>,
    ) -> Result<Option<HashSet<[u8; 32]>>, BlossomError> {
        if requested.is_empty() {
            return Ok(Some(HashSet::new()));
        }

        let url = Url::parse(&format!(
            "{}/list/{}/check",
            server.trim_end_matches('/'),
            self.keys.public_key().to_hex()
        ))
        .map_err(|err| BlossomError::UploadFailed(format!("invalid owner check URL: {err}")))?;
        let host = url.host_str().unwrap_or_default().to_string();

        let hashes: Vec<[u8; 32]> = requested.iter().copied().collect();
        let mut unconfirmed = HashSet::new();

        for chunk in hashes.chunks(UPLOAD_CHECK_BATCH_SIZE) {
            let hex_hashes: Vec<String> = chunk.iter().map(hex::encode).collect();
            let body = serde_json::to_vec(&UploadCheckRequest {
                hashes: &hex_hashes,
            })
            .map_err(|err| {
                BlossomError::UploadFailed(format!("failed to encode owner check request: {err}"))
            })?;

            let expires = Timestamp::now().as_secs().saturating_add(60);
            let event = EventBuilder::new(Kind::Custom(24242), "Check owned blobs")
                .tags([
                    Tag::custom(TagKind::custom("t"), ["list"]),
                    Tag::custom(TagKind::custom("server"), [host.as_str()]),
                    Tag::custom(TagKind::custom("expiration"), [expires.to_string()]),
                ])
                .sign_with_keys(&self.keys)
                .map_err(|err| BlossomError::Signing(err.to_string()))?;
            let token = base64::engine::general_purpose::STANDARD.encode(event.as_json());

            let response = self
                .upload_http
                .post(url.clone())
                .header(AUTHORIZATION, format!("Nostr {token}"))
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await?;

            let status = response.status();
            if status == StatusCode::NOT_FOUND
                || status == StatusCode::METHOD_NOT_ALLOWED
                || status == StatusCode::NOT_IMPLEMENTED
            {
                return Ok(None);
            }
            if status != StatusCode::OK {
                return Err(BlossomError::UploadFailed(format!(
                    "owner check returned {}",
                    status
                )));
            }

            let parsed: OwnerCheckResponse =
                bounded_descriptor_json(response, MAX_PAGE_BYTES, "owner check").await?;
            if parsed.count != chunk.len() {
                return Err(BlossomError::UploadFailed(format!(
                    "owner check returned count {}, expected {}",
                    parsed.count,
                    chunk.len()
                )));
            }
            let owned_bits = decode_upload_check_bitset(&parsed.owned, parsed.count)
                .ok_or_else(|| BlossomError::UploadFailed("invalid owner check bitset".into()))?;
            for (&hash, owned) in chunk.iter().zip(owned_bits) {
                if !owned {
                    unconfirmed.insert(hash);
                }
            }
        }

        Ok(Some(unconfirmed))
    }

    /// Check positive owner records for the client's signer on one writer.
    /// Uses `POST /list/<pubkey>/check` when supported, falling back to
    /// paginated BUD-02 `GET /list/<pubkey>`.
    pub async fn unconfirmed_owners_on_server(
        &self,
        server: &str,
        requested: &HashSet<[u8; 32]>,
    ) -> Result<HashSet<[u8; 32]>, BlossomError> {
        if let Some(unconfirmed) = self.check_owned_hashes_on_server(server, requested).await? {
            return Ok(unconfirmed);
        }
        Ok(self.scan_owner_records(server, requested, false).await?.0)
    }

    /// Plan writes for one writer, preferring `POST /list/<pubkey>/check` when
    /// available and falling back to BUD-02 timestamp-window scanning.
    pub async fn plan_owner_uploads(
        &self,
        server: &str,
        requested: &HashSet<[u8; 32]>,
    ) -> Result<OwnerUploadPlan, BlossomError> {
        if let Some(unconfirmed) = self.check_owned_hashes_on_server(server, requested).await? {
            return Ok(OwnerUploadPlan::BatchChecked { unconfirmed });
        }
        let (unconfirmed, occupied_in_latest_second) =
            self.owner_claim_window(server, requested).await?;
        Ok(OwnerUploadPlan::PagedList {
            unconfirmed,
            occupied_in_latest_second,
        })
    }

    /// Plan writes against the last observed owner timestamp, including rows from
    /// earlier pushes. Returns possible new claims and occupied slots. A small
    /// push that already fits needs only the first page. The publisher must
    /// still obtain positive owner records for every block after writing.
    pub async fn owner_claim_window(
        &self,
        server: &str,
        requested: &HashSet<[u8; 32]>,
    ) -> Result<(HashSet<[u8; 32]>, usize), BlossomError> {
        self.scan_owner_records(server, requested, true).await
    }

    async fn scan_owner_records(
        &self,
        server: &str,
        requested: &HashSet<[u8; 32]>,
        preparing_writes: bool,
    ) -> Result<(HashSet<[u8; 32]>, usize), BlossomError> {
        let mut missing = requested.clone();
        let mut until = None;
        // BUD-12 pages with `cursor`, the sha256 of the previous page's last
        // row; `until` is deprecated there and some servers ignore it. Send
        // both on the second page: a server that follows the cursor continues
        // after it, while one that pages by time re-reads the boundary second
        // and so repeats rows already seen.
        let mut cursor: Option<String> = None;
        let mut follows_cursor: Option<bool> = None;
        let mut seen = HashSet::new();
        let mut initial_bucket = 0;
        let mut first_page_at = None;
        while !missing.is_empty() {
            let page_until = if follows_cursor == Some(true) {
                None
            } else {
                until
            };
            let page = self
                .owned_list_page(server, page_until, cursor.as_deref())
                .await?;
            if preparing_writes && cursor.is_none() {
                first_page_at = Some(std::time::Instant::now());
                if let Some(newest) = page.iter().map(|row| row.uploaded).max() {
                    initial_bucket = page.iter().filter(|row| row.uploaded == newest).count();
                }
            }
            let mut hashes = Vec::with_capacity(page.len());
            for descriptor in &page {
                let mut hash = [0; 32];
                hex::decode_to_slice(&descriptor.sha256, &mut hash)
                    .map_err(|_| BlossomError::UploadFailed("invalid hash in owner list".into()))?;
                hashes.push(hash);
            }
            if cursor.is_some() && follows_cursor.is_none() {
                follows_cursor = Some(!hashes.iter().any(|hash| seen.contains(hash)));
            }
            let cursor_paging = follows_cursor == Some(true);
            let mut oldest = None;
            for (descriptor, hash) in page.iter().zip(&hashes) {
                if !cursor_paging && until.is_some_and(|until| descriptor.uploaded > until) {
                    return Err(BlossomError::UploadFailed(
                        "owner list ignored its time bound".into(),
                    ));
                }
                if !seen.insert(*hash) && cursor_paging {
                    return Err(BlossomError::UploadFailed(
                        "owner list repeated a row after its cursor".into(),
                    ));
                }
                missing.remove(hash);
                oldest = Some(oldest.map_or(descriptor.uploaded, |last: u64| {
                    last.min(descriptor.uploaded)
                }));
            }
            if page.len() < OWNER_LIST_PAGE_SIZE
                || missing.is_empty()
                || (preparing_writes && missing.len() <= OWNER_LIST_PAGE_SIZE - initial_bucket)
            {
                break;
            }
            cursor = hashes.last().map(hex::encode);
            if cursor_paging {
                continue;
            }
            let oldest = oldest.expect("a full page is nonempty");
            // Re-read the boundary second to include any rows that fell over
            // the previous page boundary. At the server's timestamp limit,
            // older seconds are still usable as positive evidence.
            until = if until == Some(oldest) {
                oldest.checked_sub(1)
            } else {
                Some(oldest)
            };
            if until.is_none() {
                break;
            }
        }
        // A full second since the page arrived means its timestamp has ended,
        // without assuming the publisher's clock agrees with the writer.
        if first_page_at.is_some_and(|time| time.elapsed() >= Duration::from_secs(1)) {
            initial_bucket = 0;
        }
        Ok((missing, initial_bucket))
    }

    async fn owned_list_page(
        &self,
        server: &str,
        until: Option<u64>,
        cursor: Option<&str>,
    ) -> Result<Vec<OwnedBlob>, BlossomError> {
        let mut url = Url::parse(&format!(
            "{}/list/{}",
            server.trim_end_matches('/'),
            self.keys.public_key().to_hex()
        ))
        .map_err(|err| BlossomError::UploadFailed(format!("invalid owner list URL: {err}")))?;
        url.query_pairs_mut()
            .append_pair("limit", &OWNER_LIST_PAGE_SIZE.to_string());
        if let Some(until) = until {
            url.query_pairs_mut()
                .append_pair("until", &until.to_string());
        }
        if let Some(cursor) = cursor {
            url.query_pairs_mut().append_pair("cursor", cursor);
        }
        let expires = Timestamp::now().as_secs().saturating_add(60);
        let event = EventBuilder::new(Kind::Custom(24242), "List owned blobs")
            .tags([
                Tag::custom(TagKind::custom("t"), ["list"]),
                Tag::custom(
                    TagKind::custom("server"),
                    [url.host_str().unwrap_or_default()],
                ),
                Tag::custom(TagKind::custom("expiration"), [expires.to_string()]),
            ])
            .sign_with_keys(&self.keys)
            .map_err(|err| BlossomError::Signing(err.to_string()))?;
        let token = base64::engine::general_purpose::STANDARD.encode(event.as_json());
        // This client disables automatic redirects. Keep author-scoped
        // credentials and ownership evidence on the selected writer.
        let response = self
            .upload_http
            .get(url)
            .header(AUTHORIZATION, format!("Nostr {token}"))
            .send()
            .await?;
        if response.status() != StatusCode::OK {
            return Err(BlossomError::UploadFailed(format!(
                "owner list returned {}",
                response.status()
            )));
        }
        let page: Vec<OwnedBlob> =
            bounded_descriptor_json(response, MAX_PAGE_BYTES, "owner list").await?;
        if page.len() > OWNER_LIST_PAGE_SIZE {
            return Err(BlossomError::UploadFailed(
                "owner list exceeded its requested page size".into(),
            ));
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn hash(index: u32) -> [u8; 32] {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&index.to_be_bytes());
        bytes
    }

    #[tokio::test]
    async fn claim_window_counts_existing_rows_before_consecutive_pushes() {
        let client = BlossomClient::new_empty(Keys::generate());
        let author = client.signer_public_key().to_hex();
        let requested: HashSet<_> = (700..1200).map(hash).collect();
        let rows = |range: std::ops::Range<u32>, timestamp: u64| {
            range.map(
                move |i| serde_json::json!({"sha256": hex::encode(hash(i)), "uploaded": timestamp}),
            )
        };
        // Exactly 1,000 rows fill the first page. The bounded scan looks at
        // the older boundary as well before allowing only 300 new claims.
        let first: Vec<_> = rows(0..700, 10).chain(rows(1200..1500, 9)).collect();
        let boundary: Vec<_> = rows(1200..1500, 9).collect();
        // A later repeat finds all 500 requested rows among the latest page.
        let repeat: Vec<_> = rows(700..1200, 11).chain(rows(0..500, 10)).collect();
        // The second request also names the first page's last row as its
        // cursor; this server pages by time and re-reads the boundary second.
        let boundary_query = format!("&until=9&cursor={}", hex::encode(hash(1499)));
        let pages = [
            (String::new(), first),
            (boundary_query, boundary),
            (String::new(), repeat),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (cursor, page) in pages {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(
                    line,
                    format!("GET /list/{author}?limit=1000{cursor} HTTP/1.1\r\n")
                );
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = serde_json::to_vec(&page).unwrap();
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                stream
                    .get_mut()
                    .write_all(headers.as_bytes())
                    .await
                    .unwrap();
                stream.get_mut().write_all(&body).await.unwrap();
            }
        });

        let (unknown, occupied) = client.owner_claim_window(&url, &requested).await.unwrap();
        assert_eq!(unknown, requested);
        assert_eq!(occupied, 700);
        assert_eq!(OWNER_LIST_PAGE_SIZE - occupied, 300);

        let (unknown, occupied) = client.owner_claim_window(&url, &requested).await.unwrap();
        assert!(unknown.is_empty());
        assert_eq!(occupied, 500);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn owner_list_follows_cursor_on_servers_that_ignore_until() {
        let client = BlossomClient::new_empty(Keys::generate());
        let author = client.signer_public_key().to_hex();
        // 2,500 rows uploaded in the same second: paging by time alone could
        // never get past the first 1,000 of them.
        let rows: Vec<[u8; 32]> = (0..2500).map(hash).collect();
        let requested: HashSet<_> = rows.iter().copied().collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let expected_prefix = format!("GET /list/{author}?limit=1000");
        let server = tokio::spawn(async move {
            let mut queries = Vec::new();
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let target = line
                    .strip_prefix(&expected_prefix)
                    .and_then(|rest| rest.strip_suffix(" HTTP/1.1\r\n"))
                    .unwrap_or_else(|| panic!("unexpected request {line:?}"))
                    .to_string();
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                // Like route96: honour `cursor` and `limit`, ignore `until`.
                let start = target
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("cursor="))
                    .map(|cursor| {
                        rows.iter()
                            .position(|row| hex::encode(row) == cursor)
                            .expect("cursor names a listed row")
                            + 1
                    })
                    .unwrap_or(0);
                let page: Vec<_> = rows[start..]
                    .iter()
                    .take(OWNER_LIST_PAGE_SIZE)
                    .map(|row| serde_json::json!({"sha256": hex::encode(row), "uploaded": 10}))
                    .collect();
                queries.push(target);
                let body = serde_json::to_vec(&page).unwrap();
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                stream
                    .get_mut()
                    .write_all(headers.as_bytes())
                    .await
                    .unwrap();
                stream.get_mut().write_all(&body).await.unwrap();
            }
            queries
        });

        let (missing, _) = client
            .scan_owner_records(&url, &requested, false)
            .await
            .unwrap();
        assert!(missing.is_empty(), "{} rows not found", missing.len());
        let queries = server.await.unwrap();
        assert_eq!(
            queries,
            vec![
                String::new(),
                format!("&until=10&cursor={}", hex::encode(hash(999))),
                format!("&cursor={}", hex::encode(hash(1999))),
            ]
        );
    }

    #[tokio::test]
    async fn owner_check_uses_batch_endpoint_and_falls_back_on_404() {
        let client = BlossomClient::new_empty(Keys::generate());
        let author = client.signer_public_key().to_hex();
        let h0 = hash(0);
        let h1 = hash(1);
        let h2 = hash(2);
        let requested: HashSet<_> = [h0, h1, h2].into_iter().collect();

        // Case 1: server implements POST /list/<author>/check.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let expected_path = format!("POST /list/{author}/check HTTP/1.1\r\n");
        let h0_hex = hex::encode(h0);
        let h2_hex = hex::encode(h2);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line, expected_path);
            let mut content_len = 0usize;
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).await.unwrap() > 0);
                if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = rest.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut body_buf = vec![0u8; content_len];
            tokio::io::AsyncReadExt::read_exact(&mut stream, &mut body_buf)
                .await
                .unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&body_buf).unwrap();
            let hashes: Vec<&str> = payload["hashes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let mut bitset = vec![0u8; hashes.len().div_ceil(8)];
            for (idx, h) in hashes.iter().enumerate() {
                if *h == h0_hex || *h == h2_hex {
                    bitset[idx / 8] |= 1 << (idx % 8);
                }
            }
            let resp_body = serde_json::to_vec(&serde_json::json!({
                "count": hashes.len(),
                "owned": base64::engine::general_purpose::STANDARD.encode(bitset),
            }))
            .unwrap();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            stream
                .get_mut()
                .write_all(headers.as_bytes())
                .await
                .unwrap();
            stream.get_mut().write_all(&resp_body).await.unwrap();
        });

        let plan = client.plan_owner_uploads(&url, &requested).await.unwrap();
        assert_eq!(
            plan,
            OwnerUploadPlan::BatchChecked {
                unconfirmed: [h1].into_iter().collect(),
            }
        );
        server.await.unwrap();

        // Case 2: third-party BUD-02 server returns 404 on /list/<author>/check -> falls back to GET /list/<author>.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let author_clone = author.clone();
        let server = tokio::spawn(async move {
            // First request: POST /list/<author>/check -> 404
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                format!("POST /list/{author_clone}/check HTTP/1.1\r\n")
            );
            let mut content_len = 0usize;
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).await.unwrap() > 0);
                if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = rest.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut discard = vec![0u8; content_len];
            tokio::io::AsyncReadExt::read_exact(&mut stream, &mut discard)
                .await
                .unwrap();
            stream
                .get_mut()
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();

            // Second request: GET /list/<author>?limit=1000 -> 200 with h0 & h2
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            line.clear();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                format!("GET /list/{author_clone}?limit=1000 HTTP/1.1\r\n")
            );
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            let resp_body = serde_json::to_vec(&serde_json::json!([
                {"sha256": hex::encode(h0), "uploaded": 42},
                {"sha256": hex::encode(h2), "uploaded": 41},
            ]))
            .unwrap();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            stream
                .get_mut()
                .write_all(headers.as_bytes())
                .await
                .unwrap();
            stream.get_mut().write_all(&resp_body).await.unwrap();
        });

        let missing = client
            .unconfirmed_owners_on_server(&url, &requested)
            .await
            .unwrap();
        assert_eq!(missing, [h1].into_iter().collect());
        server.await.unwrap();
    }
}
