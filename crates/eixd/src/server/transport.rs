use super::*;

impl Daemon {
    pub(super) async fn serve<S>(
        self: Arc<Self>,
        stream: S,
        transport: Transport,
        token: Option<String>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (read, write) = tokio::io::split(stream);
        let (tx, rx) = mpsc::channel::<ServerMessage>(SERVER_MESSAGE_QUEUE);
        let writer = tokio::spawn(write_loop(write, rx));

        // A Unix connection is trusted by its 0600 permissions, so events are
        // broadcast to every client. A TCP connection starts with no events at
        // all and only subscribes after a successful `auth`, so nothing leaks
        // before the token is checked.
        // Per-connection event filter; `None` means every session. It is
        // shared with the bus task so `session.subscribe` can narrow it.
        let filter = Arc::new(RwLock::new(None::<HashSet<SessionId>>));
        let mut bus_task = (transport == Transport::Unix)
            .then(|| spawn_bus(self.bus.clone(), tx.clone(), filter.clone()));

        let mut reader = BufReader::new(read);
        let mut frame = Vec::new();
        // Unix sockets are already protected by filesystem permissions.
        let mut authorized = transport == Transport::Unix;
        // A Unix client is the local owner; a remote one earns its level from
        // the token it presents in `auth`.
        let mut authorized_scope = TokenScope::Full;
        loop {
            let read = read_frame(&mut reader, &mut frame, MAX_FRAME_BYTES);
            let result = if authorized {
                read.await
            } else {
                match tokio::time::timeout(AUTH_TIMEOUT, read).await {
                    Ok(result) => result,
                    Err(_) => {
                        let _ = tx
                            .send(ServerMessage::Response(Response::err(
                                0,
                                "auth_timeout",
                                "authentication timed out",
                            )))
                            .await;
                        break;
                    }
                }
            };
            match result {
                Ok(true) => {}
                Ok(false) => break,
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    let _ = tx
                        .send(ServerMessage::Response(Response::err(
                            0,
                            "frame_too_large",
                            format!("request frame exceeds {MAX_FRAME_BYTES} bytes"),
                        )))
                        .await;
                    break;
                }
                Err(_) => break,
            }
            let line = match std::str::from_utf8(&frame) {
                Ok(line) => line,
                Err(_) => {
                    if tx
                        .send(ServerMessage::Response(Response::err(
                            0,
                            "bad_request",
                            "request is not valid UTF-8",
                        )))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let request = match Request::parse(line) {
                Ok(request) => request,
                Err(err) => {
                    if tx
                        .send(ServerMessage::Response(Response::err(
                            0,
                            "bad_request",
                            format!("invalid JSON request: {err}"),
                        )))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            if !authorized {
                let scope = if request.method == "auth" {
                    serde_json::from_value::<AuthParams>(request.params.clone())
                        .ok()
                        .and_then(|params| self.token_scope(&params.token, token.as_deref()))
                } else {
                    None
                };
                let Some(scope) = scope else {
                    let _ = tx
                        .send(ServerMessage::Response(Response::err(
                            request.id,
                            "unauthorized",
                            "a valid `auth` request with the server token is required",
                        )))
                        .await;
                    break;
                };
                authorized = true;
                authorized_scope = scope;
                // From here on this connection sees the same broadcast as a
                // local client.
                bus_task = Some(spawn_bus(self.bus.clone(), tx.clone(), filter.clone()));
                if tx
                    .send(ServerMessage::Response(Response::ok(
                        request.id,
                        json!({ "authenticated": true }),
                    )))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
            // Connection-local: narrow which sessions this client hears about.
            if request.method == "session.subscribe" {
                let response =
                    match serde_json::from_value::<SubscribeParams>(request.params.clone()) {
                        Ok(params) => {
                            *filter.write().await = params
                                .session_ids
                                .clone()
                                .map(|ids| ids.into_iter().collect::<HashSet<_>>());
                            Response::ok(
                                request.id,
                                json!(SubscribeResult {
                                    session_ids: params.session_ids
                                }),
                            )
                        }
                        Err(err) => Response::err(request.id, "bad_request", err.to_string()),
                    };
                if tx.send(ServerMessage::Response(response)).await.is_err() {
                    break;
                }
                continue;
            }
            let response = self
                .handle_remote_scoped(&request, authorized_scope, transport.origin())
                .await;
            if tx.send(ServerMessage::Response(response)).await.is_err() {
                break;
            }
        }

        if let Some(task) = bus_task {
            task.abort();
        }
        drop(tx);
        let _ = writer.await;
    }

    /// Capability granted by a credential. The configured `[server] token` is
    /// the owner credential and always holds `full`; paired tokens carry the
    /// level they were minted with.
    /// Capability granted by a credential. The configured `[server] token` is
    /// the owner credential and always holds `full`; paired tokens carry the
    /// level they were minted with.
    pub(crate) fn token_scope(&self, given: &str, configured: Option<&str>) -> Option<TokenScope> {
        if configured.is_some_and(|expected| secret_eq(given, expected)) {
            return Some(TokenScope::Full);
        }
        if given.trim().is_empty() {
            return None;
        }
        match self.store.use_client_token(&hash_token(given)) {
            Ok(Some(token)) => Some(token.scope),
            Ok(None) => None,
            Err(err) => {
                crate::log_error!("eixd: cannot verify a paired client token: {err:#}");
                None
            }
        }
    }

    /// Replay the result of an earlier call with the same idempotency key.
    /// Entries expire after ten minutes, which outlives a client's retries but
    /// keeps the map from growing without bound.
    /// Replay the result of an earlier call with the same idempotency key.
    /// Entries expire after ten minutes, which outlives a client's retries but
    /// keeps the map from growing without bound.
    pub(crate) fn idempotent_replay(&self, key: &str) -> Option<(u16, Value)> {
        let mut entries = self
            .idempotent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, (_, _, at)| at.elapsed() < IDEMPOTENCY_TTL);
        entries
            .get(key)
            .map(|(status, value, _)| (*status, value.clone()))
    }

    pub(crate) fn idempotent_record(&self, key: String, status: u16, value: &Value) {
        let mut entries = self
            .idempotent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries.len() >= MAX_IDEMPOTENT {
            entries.retain(|_, (_, _, at)| at.elapsed() < IDEMPOTENCY_TTL);
        }
        entries.insert(key, (status, value.clone(), Instant::now()));
    }

    /// Mint a one-time pairing code. Codes are short-lived and single use; the
    /// client redeems one over HTTP for a durable token.
    /// Mint a one-time pairing code. Codes are short-lived and single use; the
    /// client redeems one over HTTP for a durable token.
    pub(super) fn create_pairing_code(
        &self,
        name: Option<String>,
        scope: TokenScope,
    ) -> (String, i64) {
        let code = new_pairing_code();
        let expires_at = now_ms().saturating_add(PAIRING_TTL_MS);
        let name = name
            .map(|name| name.trim().chars().take(64).collect::<String>())
            .filter(|name| !name.is_empty());
        let mut codes = self
            .pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = now_ms();
        codes.retain(|_, entry| entry.expires_at > now);
        codes.insert(
            canonical_pairing_code(&code),
            PairingCode {
                expires_at,
                name,
                scope,
            },
        );
        (code, expires_at)
    }

    pub(super) fn redeem_pairing_code(&self, code: &str) -> Result<(Option<String>, TokenScope)> {
        {
            let mut failures = self
                .pairing_failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = Instant::now();
            if failures
                .window
                .is_none_or(|start| now.duration_since(start) > PAIRING_WINDOW)
            {
                failures.window = Some(now);
                failures.count = 0;
            }
            if failures.count >= PAIRING_MAX_FAILURES {
                return Err(rpc(
                    "rate_limited",
                    "too many pairing attempts; wait a minute and try again",
                ));
            }
        }

        let canonical = canonical_pairing_code(code);
        let matched = {
            let mut codes = self
                .pairing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            codes.remove(&canonical)
        };
        let valid = matched
            .as_ref()
            .is_some_and(|entry| entry.expires_at > now_ms());
        let mut failures = self
            .pairing_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if valid {
            failures.count = 0;
            Ok(matched
                .map(|entry| (entry.name, entry.scope))
                .unwrap_or((None, TokenScope::Full)))
        } else {
            failures.count = failures.count.saturating_add(1);
            Err(rpc("unauthorized", "invalid or expired pairing code"))
        }
    }

    /// Redeem a pairing code and return the plaintext token plus its metadata.
    /// The caller must show the token once; only the hash is stored.
    /// Redeem a pairing code and return the plaintext token plus its metadata.
    /// The caller must show the token once; only the hash is stored.
    pub(crate) fn pair_client(
        &self,
        code: &str,
        name: &str,
        scope: Option<TokenScope>,
    ) -> Result<(String, crate::store::ClientToken)> {
        let (stored_name, stored_scope) = self.redeem_pairing_code(code)?;
        let name: String = name.trim().chars().take(64).collect();
        let name = if name.is_empty() {
            stored_name.unwrap_or_else(|| "paired client".to_string())
        } else {
            name
        };
        // A redeemer may narrow what the code offered but never widen it.
        let scope = match scope {
            Some(given) => given.min(stored_scope),
            None => stored_scope,
        };
        let token = random_token();
        let client = self
            .store
            .create_client_token_scoped(&name, &hash_token(&token), scope)?;
        Ok((token, client))
    }

    /// Base URL for share links plus a warning when guests probably cannot
    /// reach it. `[server] public_url` wins; otherwise the HTTP listener is
    /// reused with a detected LAN address for wildcard binds.
    /// Base URL for share links plus a warning when guests probably cannot
    /// reach it. `[server] public_url` wins; otherwise the HTTP listener is
    /// reused with a detected LAN address for wildcard binds.
    pub(super) fn share_base(&self) -> Result<(String, Option<String>)> {
        let config = self.config.load();
        let Some(addr) = config
            .server
            .http
            .as_deref()
            .map(str::trim)
            .filter(|addr| !addr.is_empty())
        else {
            return Err(rpc(
                "failed_precondition",
                "sharing needs the HTTP listener; set [server] http (and [server] public_url \
                 when guests use a hostname or TLS proxy)",
            ));
        };
        if let Some(public_url) = config
            .server
            .public_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            return Ok((public_url.trim_end_matches('/').to_string(), None));
        }
        let Some((host, port)) = addr.rsplit_once(':') else {
            return Err(rpc(
                "failed_precondition",
                format!("server.http {addr:?} must be an address like 127.0.0.1:7421"),
            ));
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let (host, warning) = if host == "0.0.0.0" || host == "::" {
            match lan_address() {
                Some(ip) => (
                    format_host(&ip.to_string()),
                    Some(
                        "Generated from the listen address; set [server] public_url if guests \
                         should use another hostname."
                            .to_string(),
                    ),
                ),
                None => (
                    "127.0.0.1".to_string(),
                    Some(
                        "This link only works on this machine. Set [server] public_url to an \
                         address guests can reach."
                            .to_string(),
                    ),
                ),
            }
        } else {
            let loopback = host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
            let warning = loopback.then(|| {
                "This link only works on this machine. Set [server] public_url to an address \
                 guests can reach."
                    .to_string()
            });
            (format_host(host), warning)
        };
        Ok((format!("http://{host}:{port}"), warning))
    }

    /// Mint a share link and return its password once. Existing shares for the
    /// session are revoked first so only the newest password works.
    /// Mint a share link and return its password once. Existing shares for the
    /// session are revoked first so only the newest password works.
    pub(super) fn share_create(&self, params: ShareCreateParams) -> Result<ShareCreated> {
        let session = self.require_session(&params.session_id)?;
        // Resolve the URL before touching the database; a missing HTTP
        // listener must not revoke the previous share.
        let (base, warning) = self.share_base()?;
        self.store.revoke_shares_for_session(&session.id)?;
        let password = new_share_password();
        let salt = random_hex(16);
        let record =
            self.store
                .create_share(&session.id, &hash_share_password(&salt, &password), &salt)?;
        self.forget_share_sessions(std::slice::from_ref(&record.id));
        Ok(ShareCreated {
            url: format!("{base}/share/{}", record.id),
            id: record.id,
            session_id: session.id,
            password,
            created_at: record.created_at,
            warning,
        })
    }

    pub(super) fn share_stop(&self, params: ShareStopParams) -> Result<ShareStopResult> {
        let mut ids = Vec::new();
        let mut revoked = 0usize;
        if let Some(share_id) = params
            .share_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if let Some(share) = self.store.share(share_id)? {
                if !share.revoked && self.store.revoke_share(share_id)? {
                    ids.push(share_id.to_string());
                    revoked = 1;
                }
            }
        } else if let Some(session_id) = params.session_id.as_deref() {
            for share in self.store.list_shares(Some(session_id))? {
                if !share.revoked && self.store.revoke_share(&share.id)? {
                    ids.push(share.id);
                    revoked += 1;
                }
            }
        } else {
            return Err(rpc(
                "invalid_params",
                "share.stop needs a share_id or a session_id",
            ));
        }
        self.forget_share_sessions(&ids);
        Ok(ShareStopResult { revoked })
    }

    pub(super) fn share_list(&self) -> Result<ShareListResult> {
        let (base, _) = self.share_base().unwrap_or_default();
        let shares = self
            .store
            .list_shares(None)?
            .into_iter()
            .map(|share| ShareInfo {
                url: format!("{base}/share/{}", share.id),
                id: share.id,
                session_id: share.session_id,
                created_at: share.created_at,
                last_used_at: share.last_used_at,
                active: !share.revoked,
            })
            .collect();
        Ok(ShareListResult { shares })
    }

    /// Verify a share password and mint an in-memory browser session. The
    /// cookie token is returned once; only its hash stays in memory.
    /// Verify a share password and mint an in-memory browser session. The
    /// cookie token is returned once; only its hash stays in memory.
    pub(crate) fn share_login(&self, share_id: &str, password: &str) -> Result<String> {
        let share = self
            .store
            .share(share_id)?
            .filter(|share| !share.revoked)
            .ok_or_else(|| rpc("unauthorized", "invalid share or password"))?;
        self.check_share_attempts(share_id)?;
        let expected = hash_share_password(&share.password_salt, password);
        if !secret_eq(&expected, &share.password_hash) {
            if let Ok(mut failures) = self.share_failures.lock() {
                let entry = failures.entry(share_id.to_string()).or_default();
                entry.count = entry.count.saturating_add(1);
            }
            return Err(rpc("unauthorized", "invalid share or password"));
        }
        if let Ok(mut failures) = self.share_failures.lock() {
            failures.remove(share_id);
        }
        self.store.touch_share(share_id)?;
        let token = random_token();
        let now = now_ms();
        let mut sessions = self
            .share_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.retain(|_, session| session.expires_at > now);
        sessions.insert(
            hash_token(&token),
            ShareSession {
                share_id: share.id,
                expires_at: now.saturating_add(SHARE_SESSION_TTL_MS),
            },
        );
        Ok(token)
    }

    pub(super) fn check_share_attempts(&self, share_id: &str) -> Result<()> {
        let mut failures = self
            .share_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = failures.entry(share_id.to_string()).or_default();
        let now = Instant::now();
        if entry
            .window
            .is_none_or(|start| now.duration_since(start) > PAIRING_WINDOW)
        {
            entry.window = Some(now);
            entry.count = 0;
        }
        if entry.count >= SHARE_MAX_FAILURES {
            return Err(rpc(
                "rate_limited",
                "too many password attempts; wait a minute and try again",
            ));
        }
        Ok(())
    }

    /// True when the cookie belongs to this share, the share is still active,
    /// and the in-memory login session has not expired.
    /// True when the cookie belongs to this share, the share is still active,
    /// and the in-memory login session has not expired.
    pub(crate) fn share_authorized(&self, share_id: &str, token: Option<&str>) -> bool {
        let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) else {
            return false;
        };
        let key = hash_token(token);
        let now = now_ms();
        let session = {
            let mut sessions = self
                .share_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sessions.retain(|_, session| session.expires_at > now);
            sessions.get(&key).cloned()
        };
        let Some(session) = session else {
            return false;
        };
        if session.share_id != share_id {
            return false;
        }
        match self.store.share(share_id) {
            Ok(Some(share)) if !share.revoked => {
                let _ = self.store.touch_share(share_id);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn share_session(&self, share_id: &str) -> Result<Session> {
        let share = self
            .store
            .share(share_id)?
            .filter(|share| !share.revoked)
            .ok_or_else(|| rpc("unauthorized", "share is not active"))?;
        self.require_session(&share.session_id)
    }

    /// Project stored events into user/assistant text and image URLs for the
    /// browser. The third tuple item is the last event sequence covered, so
    /// polling does not re-read skipped tool events.
    /// Project stored events into user/assistant text and image URLs for the
    /// browser. The third tuple item is the last event sequence covered, so
    /// polling does not re-read skipped tool events.
    pub(crate) async fn share_messages(
        &self,
        share_id: &str,
        after_seq: u64,
    ) -> Result<(Vec<ShareMessage>, bool, u64)> {
        let share = self
            .store
            .share(share_id)?
            .filter(|share| !share.revoked)
            .ok_or_else(|| rpc("unauthorized", "share is not active"))?;
        let (events, has_more) = self
            .store
            .events_after_page_async(&share.session_id, after_seq, SHARE_PAGE_LIMIT)
            .await?;
        let mut next_seq = after_seq;
        let mut messages = Vec::new();
        for event in events {
            next_seq = next_seq.max(event.seq);
            if let Some(message) = share_message(share_id, &event) {
                messages.push(message);
            }
        }
        Ok((messages, has_more, next_seq))
    }

    /// Read one image attached to a shared conversation. The caller has
    /// already checked the share cookie; `BlobStore` validates the id, so a
    /// guest cannot read arbitrary files.
    /// Read one image attached to a shared conversation. The caller has
    /// already checked the share cookie; `BlobStore` validates the id, so a
    /// guest cannot read arbitrary files.
    pub(crate) async fn share_image(&self, blob: &str) -> Option<Vec<u8>> {
        self.blobs.get(blob).await.ok()
    }

    /// Submit a guest prompt through the normal queue. The session keeps its
    /// own mode and permission rules; full mode is refused because a browser
    /// guest is not the local owner.
    /// Submit a guest prompt through the normal queue. The session keeps its
    /// own mode and permission rules; full mode is refused because a browser
    /// guest is not the local owner.
    pub(crate) async fn share_prompt(
        self: &Arc<Self>,
        share_id: &str,
        text: &str,
    ) -> Result<SubmitResult> {
        let session = self.share_session(share_id)?;
        if self.session_mode(&session) == SessionMode::Full {
            return Err(rpc(
                "forbidden",
                "full-mode sessions cannot accept prompts from a share link",
            ));
        }
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err(rpc("invalid_params", "prompt must not be empty"));
        }
        self.submit_or_queue(SubmitParams {
            session_id: session.id,
            text,
            images: Vec::new(),
        })
        .await
    }

    pub(crate) fn share_cookie_secure(&self) -> bool {
        self.config
            .load()
            .server
            .public_url
            .as_deref()
            .is_some_and(|url| url.trim().starts_with("https://"))
    }

    pub(super) fn forget_share_sessions(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        if let Ok(mut sessions) = self.share_sessions.lock() {
            sessions.retain(|_, session| !ids.contains(&session.share_id));
        }
        if let Ok(mut failures) = self.share_failures.lock() {
            for id in ids {
                failures.remove(id);
            }
        }
    }

    /// Workspace a remote client may touch: the daemon's own load directory,
    /// which must be a real directory below the home directory. A daemon
    /// started at `/` or at `$HOME` would hand a shared token the whole
    /// filesystem or the whole account, so remote calls are refused instead.
    /// Workspace a remote client may touch: the daemon's own load directory,
    /// which must be a real directory below the home directory. A daemon
    /// started at `/` or at `$HOME` would hand a shared token the whole
    /// filesystem or the whole account, so remote calls are refused instead.
    pub(super) fn remote_workspace_root(&self) -> Result<PathBuf> {
        let configured = self.config.load().load_cwd.clone();
        let raw = if configured.as_os_str().is_empty() {
            std::env::current_dir().context("cannot determine daemon working directory")?
        } else {
            configured
        };
        let root = raw.canonicalize().map_err(|err| {
            rpc(
                "invalid_params",
                format!("cannot resolve daemon workspace {}: {err}", raw.display()),
            )
        })?;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .and_then(|home| home.canonicalize().ok());
        if root.parent().is_none() || home.as_deref() == Some(root.as_path()) {
            return Err(rpc(
                "forbidden",
                "remote sessions require a daemon workspace below the home directory",
            ));
        }
        Ok(root)
    }

    /// Resolve a remote path and hold it inside [`remote_workspace_root`]. This
    /// is the workspace fence for shared tokens: a token cannot walk out with
    /// `..`, an absolute path, or a symlink.
    /// Resolve a remote path and hold it inside [`remote_workspace_root`]. This
    /// is the workspace fence for shared tokens: a token cannot walk out with
    /// `..`, an absolute path, or a symlink.
    pub(super) fn validate_remote_cwd(&self, path: &Path) -> Result<PathBuf> {
        let cwd = path.canonicalize().map_err(|err| {
            rpc(
                "invalid_params",
                format!("cannot open {}: {err}", path.display()),
            )
        })?;
        if !cwd.is_dir() {
            return Err(rpc(
                "invalid_params",
                format!("{} is not a directory", cwd.display()),
            ));
        }
        let root = self.remote_workspace_root()?;
        if !cwd.starts_with(&root) {
            return Err(rpc(
                "forbidden",
                format!(
                    "remote sessions must stay under the daemon workspace {}",
                    root.display()
                ),
            ));
        }
        Ok(cwd)
    }

    /// Remote call carrying the capability of the credential that authorized
    /// it. `TokenScope::Read` cannot mutate, `Submit` cannot approve or run
    /// work outside the sandbox, `Approve` cannot change daemon credentials.
    /// `origin` keeps the few owner-only actions on the Unix socket.
    /// Remote call carrying the capability of the credential that authorized
    /// it. `TokenScope::Read` cannot mutate, `Submit` cannot approve or run
    /// work outside the sandbox, `Approve` cannot change daemon credentials.
    /// `origin` keeps the few owner-only actions on the Unix socket.
    pub(crate) async fn handle_remote_scoped(
        self: &Arc<Self>,
        request: &Request,
        scope: TokenScope,
        origin: Origin,
    ) -> Response {
        let needed = required_scope(&request.method);
        if !scope.allows(needed) {
            return Response::err(
                request.id,
                "forbidden",
                format!(
                    "`{}` needs the `{}` scope; this token has `{}`",
                    request.method,
                    needed.as_str(),
                    scope.as_str()
                ),
            );
        }
        self.handle_from(request, origin).await
    }
}
