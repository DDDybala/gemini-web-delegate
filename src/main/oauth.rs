use axum::{
    Router,
    body::Body,
    extract::{Query, Request, State},
    http::{
        HeaderMap, HeaderValue, Method, StatusCode, Uri,
        header::{
            AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE,
            WWW_AUTHENTICATE,
        },
    },
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use gemlatch::fs_util::{hex_lower, write_secret_atomic};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;

const ACCESS_TTL: u64 = 30 * 86_400;
const OWNER_COOKIE_TTL: u64 = 30 * 86_400;
const OWNER_COOKIE: &str = "mcp_owner";
const SCOPES: [&str; 2] = ["mcp:read", "mcp:write"];
const CORS: &[(&str, &str)] = &[
    ("Access-Control-Allow-Origin", "*"),
    (
        "Access-Control-Allow-Methods",
        "GET, POST, DELETE, HEAD, OPTIONS",
    ),
    (
        "Access-Control-Allow-Headers",
        "Content-Type, Authorization, Accept, Mcp-Session-Id, Last-Event-ID, Mcp-Protocol-Version",
    ),
    ("Access-Control-Expose-Headers", "Mcp-Session-Id"),
];

#[derive(Clone, Debug)]
pub(super) struct OAuthConfig {
    pub(super) conf_dir: PathBuf,
    pub(super) public_host: String,
    pub(super) access_ttl_sec: u64,
    pub(super) refresh_ttl_sec: u64,
    pub(super) refresh_rotate: bool,
    pub(super) trusted_redirect_hosts: HashSet<String>,
}
impl OAuthConfig {
    pub(super) fn new(conf_dir: PathBuf, public_host: String) -> Self {
        Self {
            conf_dir,
            public_host,
            access_ttl_sec: ACCESS_TTL,
            refresh_ttl_sec: 0,
            refresh_rotate: false,
            trusted_redirect_hosts: ["oauth-redirect.googleusercontent.com", "gemini.google.com"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }
    pub(super) fn public_base(&self) -> String {
        format!("https://{}", self.public_host)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.conf_dir.join(name)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct OAuthClient {
    secret: String,
    redirect_uris: Vec<String>,
    name: String,
    created: u64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct AuthCodeRecord {
    client_id: String,
    redirect_uri: String,
    challenge: Option<String>,
    method: String,
    scope: String,
    resource: String,
    exp: f64,
    used: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct TokenRecord {
    client_id: String,
    scope: String,
    exp: f64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct OAuthStore {
    clients: BTreeMap<String, OAuthClient>,
    codes: BTreeMap<String, AuthCodeRecord>,
    access: BTreeMap<String, TokenRecord>,
    refresh: BTreeMap<String, TokenRecord>,
}
#[derive(Default)]
struct RateState {
    auth_fails: Vec<Instant>,
    dcr_times: Vec<Instant>,
}
struct CachedStore {
    data: OAuthStore,
    last_purge: Instant,
}

#[derive(Clone)]
pub(super) struct OAuthState {
    config: Arc<OAuthConfig>,
    master_bearer: Arc<str>,
    owner_code: Arc<str>,
    cookie_secret: Arc<str>,
    store: Arc<RwLock<CachedStore>>,
    rate: Arc<Mutex<RateState>>,
}
impl OAuthState {
    pub(super) fn initialize(config: OAuthConfig) -> std::io::Result<Self> {
        fs::create_dir_all(&config.conf_dir)?;
        let load = |n: &str| -> std::io::Result<Arc<str>> {
            let p = config.path(n);
            if !p.exists() {
                write_secret_atomic(&p, random_token(32).as_bytes())?;
            }
            Ok(read_secret(&p)?.into())
        };
        let (master_bearer, owner_code, cookie_secret) = (
            load("master_bearer")?,
            load("owner_code")?,
            load("cookie_secret")?,
        );
        let sp = config.path("store.json");
        let mut data: OAuthStore = fs::read_to_string(&sp)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        data.purge_expired();
        write_secret_atomic(
            &sp,
            serde_json::to_string(&data)
                .map_err(std::io::Error::other)?
                .as_bytes(),
        )?;
        Ok(Self {
            config: Arc::new(config),
            master_bearer,
            owner_code,
            cookie_secret,
            store: Arc::new(RwLock::new(CachedStore {
                data,
                last_purge: Instant::now(),
            })),
            rate: Arc::new(Mutex::new(RateState::default())),
        })
    }
    fn save_store(&self, store: &OAuthStore) -> std::io::Result<()> {
        write_secret_atomic(
            &self.config.path("store.json"),
            serde_json::to_string(store)
                .map_err(std::io::Error::other)?
                .as_bytes(),
        )
    }
    fn check_bearer(&self, token: &str) -> bool {
        if !self.master_bearer.is_empty() && ct_eq(token, &self.master_bearer) {
            return true;
        }
        let now = now_secs();
        let (valid, purge) = {
            let g = self.store.read().expect("oauth read");
            (
                g.data.access.get(token).is_some_and(|r| r.exp >= now),
                g.last_purge.elapsed() >= Duration::from_secs(60) && g.data.has_expired(now),
            )
        };
        if purge {
            let mut g = self.store.write().expect("oauth write");
            if g.data.purge_expired() {
                let _ = self.save_store(&g.data);
            }
            g.last_purge = Instant::now();
        }
        valid
    }
}
impl OAuthStore {
    fn has_expired(&self, now: f64) -> bool {
        self.codes.values().any(|v| v.exp < now)
            || self.access.values().any(|v| v.exp < now)
            || self.refresh.values().any(|v| v.exp < now)
    }
    fn purge_expired(&mut self) -> bool {
        let (now, before) = (
            now_secs(),
            self.codes.len() + self.access.len() + self.refresh.len(),
        );
        self.codes.retain(|_, v| v.exp >= now);
        self.access.retain(|_, v| v.exp >= now);
        self.refresh.retain(|_, v| v.exp >= now);
        before != self.codes.len() + self.access.len() + self.refresh.len()
    }
}

pub(super) fn routes(state: OAuthState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { (StatusCode::OK, "ok") }))
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource).options(cors_preflight),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server).options(cors_preflight),
        )
        .route(
            "/oauth/register",
            post(dcr_register).options(cors_preflight),
        )
        .route(
            "/oauth/authorize",
            get(authorize_form).post(authorize_submit),
        )
        .route("/oauth/token", post(token_exchange).options(cors_preflight))
        .with_state(state)
}

pub(super) async fn authenticate_bearer_or_cors(
    State(oauth): State<OAuthState>,
    req: Request,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS {
        return cors_preflight().await;
    }
    let tok = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.get(..7)?
                .eq_ignore_ascii_case("bearer ")
                .then(|| v[7..].trim())
                .filter(|t| !t.is_empty())
        });
    if !tok.is_some_and(|t| oauth.check_bearer(t)) {
        let base = oauth.config.public_base();
        let mut r = json_resp(
            StatusCode::UNAUTHORIZED,
            json!({"jsonrpc": "2.0", "id": Value::Null, "error": {"code": -32001, "message": format!("missing or invalid Bearer token. Use OAuth at {base}/.well-known/oauth-authorization-server")}}),
        );
        if let Ok(h) = HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
        )) {
            r.headers_mut().insert(WWW_AUTHENTICATE, h);
        }
        return r;
    }
    let mut r = next.run(req).await;
    add_hdrs(r.headers_mut(), CORS);
    r
}

fn add_hdrs(h: &mut HeaderMap, pairs: &[(&'static str, &'static str)]) {
    for &(k, v) in pairs {
        h.insert(k, HeaderValue::from_static(v));
    }
}
async fn cors_preflight() -> Response {
    let mut r = StatusCode::NO_CONTENT.into_response();
    add_hdrs(r.headers_mut(), CORS);
    r
}
fn cors_json(body: Value) -> Response {
    let mut r = json_resp(StatusCode::OK, body);
    r.headers_mut()
        .insert("Access-Control-Allow-Origin", HeaderValue::from_static("*"));
    r
}
fn oauth_err(status: StatusCode, code: &str) -> Response {
    json_resp(status, json!({"error": code}))
}
fn bad_req(code: &str) -> Response {
    oauth_err(StatusCode::BAD_REQUEST, code)
}
fn rate_lim(retry: u64) -> Response {
    let mut r = oauth_err(StatusCode::TOO_MANY_REQUESTS, "too_many_requests");
    if let Ok(h) = HeaderValue::from_str(&retry.to_string()) {
        r.headers_mut().insert("Retry-After", h);
    }
    r
}
async fn protected_resource(State(oauth): State<OAuthState>) -> Response {
    let b = oauth.config.public_base();
    cors_json(
        json!({"resource": format!("{b}/mcp"), "authorization_servers": [b], "scopes_supported": SCOPES, "bearer_methods_supported": ["header"]}),
    )
}
async fn authorization_server(State(oauth): State<OAuthState>) -> Response {
    let b = oauth.config.public_base();
    cors_json(
        json!({"issuer": b, "authorization_endpoint": format!("{b}/oauth/authorize"), "token_endpoint": format!("{b}/oauth/token"), "registration_endpoint": format!("{b}/oauth/register"), "response_types_supported": ["code"], "grant_types_supported": ["authorization_code", "refresh_token"], "code_challenge_methods_supported": ["S256"], "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post", "none"], "scopes_supported": SCOPES}),
    )
}

async fn dcr_register(State(oauth): State<OAuthState>, body: axum::body::Bytes) -> Response {
    if let Some(r) = oauth.rate.lock().expect("rate").check_window(true) {
        return rate_lim(r);
    }
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&body) else {
        return bad_req("invalid_request");
    };
    let Some(uris) = obj
        .get("redirect_uris")
        .and_then(Value::as_array)
        .filter(|u| !u.is_empty() && u.len() <= 10)
        .and_then(|u| {
            u.iter()
                .map(|v| {
                    v.as_str()
                        .filter(|u| valid_redirect_uri(u))
                        .map(str::to_owned)
                })
                .collect::<Option<Vec<_>>>()
        })
    else {
        return bad_req("invalid_redirect_uri");
    };
    let (cid, csec, name): (String, String, String) = (
        new_id("mcp_cli", 12),
        random_token(32),
        obj.get("client_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(120)
            .collect(),
    );
    {
        let mut g = oauth.store.write().expect("oauth write");
        g.data.purge_expired();
        if g.data.clients.len() >= 200 {
            let active: HashSet<&str> = g
                .data
                .access
                .values()
                .chain(g.data.refresh.values())
                .map(|t| t.client_id.as_str())
                .collect();
            let mut evict: Vec<_> = g
                .data
                .clients
                .iter()
                .filter(|(id, _)| !active.contains(id.as_str()))
                .map(|(id, c)| (c.created, id.clone()))
                .collect();
            evict.sort();
            for (_, old) in evict {
                if g.data.clients.len() < 200 {
                    break;
                }
                g.data.clients.remove(&old);
            }
            if g.data.clients.len() >= 200 {
                return json_resp(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({"error": "too_many_requests", "error_description": "client registration limit reached"}),
                );
            }
        }
        g.data.clients.insert(
            cid.clone(),
            OAuthClient {
                secret: csec.clone(),
                redirect_uris: uris.clone(),
                name,
                created: now_secs() as u64,
            },
        );
        if let Err(e) = oauth.save_store(&g.data) {
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "server_error", "error_description": e.to_string()}),
            );
        }
        g.last_purge = Instant::now();
    }
    json_resp(
        StatusCode::CREATED,
        json!({"client_id": cid, "client_secret": csec, "redirect_uris": uris, "token_endpoint_auth_method": "client_secret_post", "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"], "scope": SCOPES.join(" ")}),
    )
}

fn param<'a>(m: &'a BTreeMap<String, String>, k: &str, d: &'a str) -> &'a str {
    m.get(k)
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(d)
}
fn valid_client_redir(c: &OAuthClient, u: &str) -> bool {
    c.redirect_uris.iter().any(|x| x == u) && valid_redirect_uri(u)
}
struct AuthParams<'a> {
    cid: &'a str,
    redir: &'a str,
    state: &'a str,
    chal: &'a str,
    res: &'a str,
    scope: &'a str,
    method: &'a str,
}
impl<'a> AuthParams<'a> {
    fn parse(m: &'a BTreeMap<String, String>, ds: &'a str) -> Self {
        Self {
            cid: param(m, "client_id", ""),
            redir: param(m, "redirect_uri", ""),
            state: param(m, "state", ""),
            chal: param(m, "code_challenge", ""),
            res: param(m, "resource", ""),
            scope: param(m, "scope", ds),
            method: param(m, "code_challenge_method", "S256"),
        }
    }
}

async fn authorize_form(
    State(oauth): State<OAuthState>,
    Query(q): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let (ds, p) = (SCOPES.join(" "), AuthParams::parse(&q, ""));
    let scope = if p.scope.is_empty() {
        ds.as_str()
    } else {
        p.scope
    };
    if param(&q, "response_type", "") != "code" || p.cid.is_empty() || p.redir.is_empty() {
        return bad_req("invalid_request");
    }
    let Some(cli) = oauth
        .store
        .read()
        .expect("oauth read")
        .data
        .clients
        .get(p.cid)
        .cloned()
    else {
        return bad_req("invalid_client");
    };
    if !valid_client_redir(&cli, p.redir) {
        return bad_req("invalid_redirect_uri");
    }
    if cli.secret.trim().is_empty() && (p.chal.is_empty() || p.method != "S256") {
        return bad_req("invalid_request");
    }
    let (cookie, rhost) = (
        valid_owner_cookie(&headers, &oauth.cookie_secret),
        redirect_host(p.redir),
    );
    let trusted = oauth.config.trusted_redirect_hosts.contains(&rhost);
    let auth_block = if cookie.is_some() && trusted {
        "<p>已登录本机授权会话，点击下方按钮即可完成批准。</p>"
    } else {
        "<p>请输入本机 <code>owner_code</code> 以批准连接：</p><p><input type=\"password\" name=\"owner_code\" placeholder=\"owner code\" style=\"width:100%;padding:8px\"></p>"
    };
    let warn = if trusted {
        String::new()
    } else {
        format!(
            "<p style=\"border:2px solid #c00;padding:8px;color:#900\">警告：回调域名 <b>{}</b> 不在信任列表中。</p>",
            html_escape(&rhost)
        )
    };
    let csrf = issue_csrf(
        &oauth.cookie_secret,
        cookie.as_deref().unwrap_or(""),
        p.cid,
        p.redir,
    );
    let who = if cli.name.trim().is_empty() {
        format!("<code>{}</code>", html_escape(p.cid))
    } else {
        format!(
            "{} (<code>{}</code>)",
            html_escape(cli.name.trim()),
            html_escape(p.cid)
        )
    };
    let hidden: String = [
        ("csrf_token", csrf.as_str()),
        ("client_id", p.cid),
        ("redirect_uri", p.redir),
        ("state", p.state),
        ("scope", scope),
        ("code_challenge", p.chal),
        ("code_challenge_method", p.method),
        ("resource", p.res),
    ]
    .into_iter()
    .map(|(k, v)| {
        format!(
            "<input type=\"hidden\" name=\"{k}\" value=\"{}\">",
            html_escape(v)
        )
    })
    .collect();
    let mut r = Html(format!("<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>MCP 连接授权</title></head><body style=\"font-family:sans-serif;max-width:560px;margin:40px auto\"><h2>MCP 连接授权</h2><p>客户端 {who} 请求接入 <code>/mcp</code>。</p><p style=\"word-break:break-all\">回调目标：<b>{}</b><br><code>{}</code></p>{warn}<form method=\"post\" action=\"/oauth/authorize\">{auth_block}{hidden}<p><button type=\"submit\" style=\"padding:8px 24px\">批准接入</button></p></form></body></html>", html_escape(&rhost), html_escape(p.redir))).into_response();
    r.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    add_hdrs(
        r.headers_mut(),
        &[
            ("X-Frame-Options", "DENY"),
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
        ],
    );
    r
}

async fn authorize_submit(
    State(oauth): State<OAuthState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (form, ds) = (parse_form(&body), SCOPES.join(" "));
    let p = AuthParams::parse(&form, &ds);
    let (cookie, trusted) = (
        valid_owner_cookie(&headers, &oauth.cookie_secret),
        oauth
            .config
            .trusted_redirect_hosts
            .contains(&redirect_host(p.redir)),
    );
    let via_code = if cookie.as_deref().is_some_and(|cv| {
        trusted
            && valid_csrf(
                &oauth.cookie_secret,
                param(&form, "csrf_token", ""),
                cv,
                p.cid,
                p.redir,
            )
    }) {
        false
    } else {
        let supplied = param(&form, "owner_code", "");
        if cookie.is_some() && trusted && supplied.is_empty() {
            return oauth_err(StatusCode::FORBIDDEN, "invalid_csrf");
        }
        if let Some(r) = oauth.rate.lock().expect("rate").check_window(false) {
            return rate_lim(r);
        }
        if oauth.owner_code.is_empty() || !ct_eq(supplied, &oauth.owner_code) {
            oauth.rate.lock().expect("rate").record_fail();
            return oauth_err(StatusCode::FORBIDDEN, "access_denied");
        }
        oauth.rate.lock().expect("rate").auth_fails.clear();
        true
    };
    let code = new_id("mcp_code", 24);
    {
        let mut g = oauth.store.write().expect("oauth write");
        let Some(cli) = g.data.clients.get(p.cid).cloned() else {
            return bad_req("invalid_request");
        };
        if !valid_client_redir(&cli, p.redir)
            || (!p.chal.is_empty() && p.method != "S256")
            || (cli.secret.trim().is_empty() && p.chal.is_empty())
        {
            return bad_req("invalid_request");
        }
        g.data.codes.insert(
            code.clone(),
            AuthCodeRecord {
                client_id: p.cid.into(),
                redirect_uri: p.redir.into(),
                challenge: (!p.chal.is_empty()).then(|| p.chal.into()),
                method: p.method.into(),
                scope: p.scope.into(),
                resource: p.res.into(),
                exp: now_secs() + 600.0,
                used: false,
            },
        );
        if let Err(e) = oauth.save_store(&g.data) {
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "server_error", "error_description": e.to_string()}),
            );
        }
    }
    let sep = if p.redir.contains('?') { '&' } else { '?' };
    let mut q = format!("code={}", url_encode(&code));
    if !p.state.is_empty() {
        q.push_str("&state=");
        q.push_str(&url_encode(p.state));
    }
    let mut r = StatusCode::FOUND.into_response();
    if let Ok(h) = HeaderValue::from_str(&format!("{}{sep}{q}", p.redir)) {
        r.headers_mut().insert(LOCATION, h);
    }
    r.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let exp = cookie
        .as_deref()
        .and_then(|v| v.split('.').next()?.parse::<u64>().ok())
        .unwrap_or(0);
    if (via_code || exp.saturating_sub(now_secs() as u64) < OWNER_COOKIE_TTL / 2)
        && !oauth.cookie_secret.is_empty()
    {
        let new_exp = now_secs() as u64 + OWNER_COOKIE_TTL;
        let val = format!(
            "{new_exp}.{}",
            hmac_sha256_hex(
                oauth.cookie_secret.as_bytes(),
                format!("owner:{new_exp}").as_bytes()
            )
        );
        if let Ok(h) = HeaderValue::from_str(&format!(
            "{OWNER_COOKIE}={val}; Max-Age={OWNER_COOKIE_TTL}; Path=/oauth; HttpOnly; Secure; SameSite=Lax"
        )) {
            r.headers_mut().insert(SET_COOKIE, h);
        }
    }
    r
}

fn issue_tokens(
    oauth: &OAuthState,
    g: &mut CachedStore,
    cid: String,
    scope: String,
    existing_rt: Option<String>,
) -> Response {
    let at = new_id("mcp_at", 32);
    g.data.access.insert(
        at.clone(),
        TokenRecord {
            client_id: cid.clone(),
            scope: scope.clone(),
            exp: now_secs() + oauth.config.access_ttl_sec as f64,
        },
    );
    let rt = match existing_rt {
        Some(old) if !oauth.config.refresh_rotate => old,
        maybe_old => {
            if let Some(old) = maybe_old {
                g.data.refresh.remove(&old);
            }
            let (nrt, exp) = (
                new_id("mcp_rt", 32),
                now_secs()
                    + if oauth.config.refresh_ttl_sec > 0 {
                        oauth.config.refresh_ttl_sec as f64
                    } else {
                        100.0 * 365.0 * 86_400.0
                    },
            );
            g.data.refresh.insert(
                nrt.clone(),
                TokenRecord {
                    client_id: cid,
                    scope: scope.clone(),
                    exp,
                },
            );
            nrt
        }
    };
    let _ = oauth.save_store(&g.data);
    g.last_purge = Instant::now();
    json_resp(
        StatusCode::OK,
        json!({"access_token": at, "token_type": "Bearer", "expires_in": oauth.config.access_ttl_sec, "refresh_token": rt, "scope": scope}),
    )
}

async fn token_exchange(
    State(oauth): State<OAuthState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let is_json = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    let form = if is_json {
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&body) else {
            return bad_req("invalid_request");
        };
        obj.into_iter()
            .filter_map(|(k, v)| match v {
                Value::String(s) => Some((k, s)),
                Value::Number(n) => Some((k, n.to_string())),
                Value::Bool(b) => Some((k, b.to_string())),
                _ => None,
            })
            .collect()
    } else {
        parse_form(&body)
    };
    let (cid, csec) = extract_client_auth(&headers, &form);
    let mut g = oauth.store.write().expect("oauth write");
    g.data.purge_expired();
    let authed = g
        .data
        .clients
        .get(&cid)
        .is_some_and(|c| c.secret.is_empty() || (!csec.is_empty() && ct_eq(&csec, &c.secret)));
    match param(&form, "grant_type", "") {
        "authorization_code" => {
            let (code, ver, redir) = (
                param(&form, "code", ""),
                param(&form, "code_verifier", ""),
                param(&form, "redirect_uri", ""),
            );
            if code.is_empty() || redir.is_empty() {
                return bad_req("invalid_request");
            }
            let Some(rec) = g.data.codes.get(code).cloned() else {
                return bad_req("invalid_grant");
            };
            if rec.used || rec.redirect_uri != redir {
                return bad_req("invalid_grant");
            }
            if rec.client_id != cid || !authed {
                return bad_req("invalid_client");
            }
            if let Some(chal) = rec.challenge.as_deref()
                && ((!rec.method.is_empty() && rec.method != "S256")
                    || ver.is_empty()
                    || !ct_eq(&pkce_s256(ver), chal))
            {
                return bad_req("invalid_grant");
            }
            g.data.codes.remove(code);
            issue_tokens(
                &oauth,
                &mut g,
                cid,
                if rec.scope.is_empty() {
                    SCOPES.join(" ")
                } else {
                    rec.scope
                },
                None,
            )
        }
        "refresh_token" => {
            let rt = param(&form, "refresh_token", "").to_owned();
            if rt.is_empty() {
                return bad_req("invalid_request");
            }
            let Some(rec) = g.data.refresh.get(&rt).cloned() else {
                return bad_req("invalid_grant");
            };
            if rec.client_id != cid || !authed {
                return bad_req("invalid_grant");
            }
            issue_tokens(&oauth, &mut g, cid, rec.scope, Some(rt))
        }
        _ => bad_req("unsupported_grant_type"),
    }
}

fn json_resp(status: StatusCode, body: Value) -> Response {
    let mut r = Response::new(Body::from(
        serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec()),
    ));
    *r.status_mut() = status;
    add_hdrs(
        r.headers_mut(),
        &[
            ("Content-Type", "application/json"),
            ("Cache-Control", "no-store"),
            ("Pragma", "no-cache"),
        ],
    );
    r
}
fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}
fn new_id(p: &str, n: usize) -> String {
    format!("{p}_{}", random_token(n))
}
fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}
fn pkce_s256(v: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes()))
}
fn random_token(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::fill(b.as_mut_slice());
    URL_SAFE_NO_PAD.encode(b)
}
fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    let mut kb = [0u8; 64];
    if key.len() > 64 {
        kb[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        kb[..key.len()].copy_from_slice(key);
    }
    let (mut ip, mut op) = ([0x36u8; 64], [0x5cu8; 64]);
    for i in 0..64 {
        ip[i] ^= kb[i];
        op[i] ^= kb[i];
    }
    hex_lower(
        &Sha256::new()
            .chain_update(op)
            .chain_update(Sha256::new().chain_update(ip).chain_update(data).finalize())
            .finalize(),
    )
}
fn read_secret(p: &Path) -> std::io::Result<String> {
    let raw = fs::read(p)?;
    let dec = match raw.as_slice() {
        [0xff, 0xfe, r @ ..] => String::from_utf16_lossy(
            &r.as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect::<Vec<_>>(),
        ),
        [0xfe, 0xff, r @ ..] => String::from_utf16_lossy(
            &r.as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_be_bytes(c))
                .collect::<Vec<_>>(),
        ),
        _ => String::from_utf8_lossy(raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&raw))
            .into_owned(),
    };
    Ok(dec.trim().to_owned())
}
fn valid_redirect_uri(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.contains(['#', '\\'])
        || raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || !c.is_ascii())
    {
        return false;
    }
    let Ok(uri) = raw.parse::<Uri>() else {
        return false;
    };
    let (Some(s), Some(a)) = (uri.scheme_str(), uri.authority()) else {
        return false;
    };
    !a.as_str().contains('@')
        && match s {
            "https" => !a.host().is_empty(),
            "http" => matches!(a.host(), "localhost" | "127.0.0.1" | "[::1]"),
            _ => false,
        }
}
fn redirect_host(raw: &str) -> String {
    raw.parse::<Uri>()
        .ok()
        .and_then(|u| u.authority().map(|a| a.host().to_ascii_lowercase()))
        .unwrap_or_default()
}
fn valid_owner_cookie(headers: &HeaderMap, key: &str) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    let (now, prefix) = (now_secs() as u64, format!("{OWNER_COOKIE}="));
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|r| r.split(';'))
        .find_map(|p| {
            let (es, sig) = p.trim().strip_prefix(&prefix)?.split_once('.')?;
            let exp = es.parse::<u64>().ok()?;
            (exp >= now
                && !sig.is_empty()
                && ct_eq(
                    sig,
                    &hmac_sha256_hex(key.as_bytes(), format!("owner:{exp}").as_bytes()),
                ))
            .then(|| format!("{es}.{sig}"))
        })
}
fn csrf_sig(key: &str, exp: u64, nonce: &str, cv: &str, cid: &str, redir: &str) -> String {
    let bind = if cv.is_empty() {
        String::new()
    } else {
        hex_lower(&Sha256::digest(cv.as_bytes()))
    };
    hmac_sha256_hex(
        key.as_bytes(),
        serde_json::to_string(&json!(["csrf-v2", exp, nonce, bind, cid, redir]))
            .unwrap_or_default()
            .as_bytes(),
    )
}
fn issue_csrf(key: &str, cv: &str, cid: &str, redir: &str) -> String {
    let (exp, n) = (now_secs() as u64 + 900, random_token(16));
    format!("{exp}.{n}.{}", csrf_sig(key, exp, &n, cv, cid, redir))
}
fn valid_csrf(key: &str, tok: &str, cv: &str, cid: &str, redir: &str) -> bool {
    let mut p = tok.split('.');
    let (Some(es), Some(n), Some(sig), None) = (p.next(), p.next(), p.next(), p.next()) else {
        return false;
    };
    es.parse::<u64>().ok().is_some_and(|exp| {
        !key.is_empty()
            && exp >= now_secs() as u64
            && !n.is_empty()
            && !sig.is_empty()
            && ct_eq(sig, &csrf_sig(key, exp, n, cv, cid, redir))
    })
}
impl RateState {
    fn check_window(&mut self, is_dcr: bool) -> Option<u64> {
        let (times, win, max, now) = if is_dcr {
            (&mut self.dcr_times, 3600u64, 30usize, Instant::now())
        } else {
            (&mut self.auth_fails, 300, 5, Instant::now())
        };
        times.retain(|t| now.saturating_duration_since(*t).as_secs() < win);
        if times.len() >= max {
            return Some(
                win.saturating_sub(now.saturating_duration_since(times[0]).as_secs())
                    .max(1),
            );
        }
        if is_dcr {
            times.push(now);
        }
        None
    }
    fn record_fail(&mut self) {
        let now = Instant::now();
        self.auth_fails
            .retain(|t| now.saturating_duration_since(*t).as_secs() < 300);
        self.auth_fails.push(now);
    }
}
fn parse_form(body: &[u8]) -> BTreeMap<String, String> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (url_decode(k), url_decode(v))
        })
        .collect()
}
fn extract_client_auth(headers: &HeaderMap, form: &BTreeMap<String, String>) -> (String, String) {
    if let Some(a) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok())
        && a.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("basic "))
        && let Ok(dec) = base64::engine::general_purpose::STANDARD.decode(a[6..].trim())
        && let Ok(t) = String::from_utf8(dec)
        && let Some((c, s)) = t.split_once(':')
    {
        return (c.to_owned(), s.to_owned());
    }
    (
        form.get("client_id").cloned().unwrap_or_default(),
        form.get("client_secret").cloned().unwrap_or_default(),
    )
}
fn url_decode(s: &str) -> String {
    let (raw, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < raw.len() {
        match raw[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < raw.len() => {
                if let Some(v) = std::str::from_utf8(&raw[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(raw[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::middleware;
    #[test]
    fn pkce_s256_and_hmac_work_deterministically() {
        assert_eq!(
            pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let s = hmac_sha256_hex(b"secret", b"owner:123");
        assert!(s.len() == 64 && s == hmac_sha256_hex(b"secret", b"owner:123"));
    }
    #[test]
    fn redirect_uri_validation_matches_oauth_safety_policy() {
        for ok in [
            "https://gemini.google.com/oauth/cb",
            "http://127.0.0.1:8080/cb",
            "http://localhost:3000/cb",
        ] {
            assert!(valid_redirect_uri(ok));
        }
        for bad in [
            "http://example.com/cb",
            "https://gemini.google.com/cb#frag",
            "https://user@gemini.google.com/cb",
        ] {
            assert!(!valid_redirect_uri(bad));
        }
    }
    #[tokio::test]
    async fn full_oauth_dcr_pkce_refresh_and_bearer_flow_over_http() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let dir = tempfile::tempdir().unwrap();
        let state = OAuthState::initialize(OAuthConfig::new(
            dir.path().to_path_buf(),
            "test.ts.net".into(),
        ))
        .unwrap();
        let owner_code = read_secret(&state.config.path("owner_code")).unwrap();
        let router = routes(state.clone()).merge(
            Router::new()
                .route("/mcp", post(|| async { (StatusCode::OK, "mcp_ok") }))
                .route_layer(middleware::from_fn_with_state(
                    state,
                    authenticate_bearer_or_cors,
                )),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        async fn post_raw(
            addr: std::net::SocketAddr,
            path: &str,
            ct: Option<&str>,
            auth: Option<&str>,
            body: &str,
        ) -> String {
            let mut req =
                format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
            if let Some(c) = ct {
                req.push_str(&format!("Content-Type: {c}\r\n"));
            }
            if let Some(a) = auth {
                req.push_str(&format!("Authorization: {a}\r\n"));
            }
            req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut b = Vec::new();
            s.read_to_end(&mut b).await.unwrap();
            String::from_utf8_lossy(&b).into_owned()
        }
        let dcr = post_raw(addr, "/oauth/register", Some("application/json"), None, r#"{"client_name":"gemini","redirect_uris":["https://oauth-redirect.googleusercontent.com/r"]}"#).await;
        assert!(dcr.starts_with("HTTP/1.1 201"));
        let dj: Value = serde_json::from_str(dcr.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let (cid, csec, ver) = (
            dj["client_id"].as_str().unwrap(),
            dj["client_secret"].as_str().unwrap(),
            "verifier-0123456789abcdef-0123456789abcdef",
        );
        let auth = post_raw(addr, "/oauth/authorize", Some("application/x-www-form-urlencoded"), None, &format!("client_id={}&redirect_uri=https%3A%2F%2Foauth-redirect.googleusercontent.com%2Fr&state=st1&code_challenge={}&code_challenge_method=S256&owner_code={}", url_encode(cid), pkce_s256(ver), url_encode(&owner_code))).await;
        assert!(auth.starts_with("HTTP/1.1 302"));
        let code = auth
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("location:"))
            .unwrap()
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .trim();
        let tok = post_raw(addr, "/oauth/token", Some("application/x-www-form-urlencoded"), None, &format!("grant_type=authorization_code&code={}&code_verifier={}&redirect_uri=https%3A%2F%2Foauth-redirect.googleusercontent.com%2Fr&client_id={}&client_secret={}", url_encode(code), url_encode(ver), url_encode(cid), url_encode(csec))).await;
        assert!(tok.starts_with("HTTP/1.1 200"));
        let at = serde_json::from_str::<Value>(tok.split("\r\n\r\n").nth(1).unwrap()).unwrap()["access_token"].as_str().unwrap().to_owned();
        assert!(
            post_raw(addr, "/mcp", None, None, "{}")
                .await
                .starts_with("HTTP/1.1 401")
        );
        let ok = post_raw(addr, "/mcp", None, Some(&format!("Bearer {at}")), "{}").await;
        assert!(ok.starts_with("HTTP/1.1 200") && ok.ends_with("mcp_ok"));
        srv.abort();
    }
}
