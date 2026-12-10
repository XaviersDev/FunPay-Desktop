//! Клиент FunPay: куки (golden_key, PHPSESSID, golden_seal), runner, чаты, отправка, загрузки.
//! Логика сессии повторяет FpSession.kt из Android-приложения.

use crate::parse::{self, AppData, AuthorCtx, ChatItem, ChatPage, ChatPanel, Message};

/// Ответ одного опроса runner.
#[derive(Default)]
pub struct PollOut {
    /// новый список чатов (None: без изменений)
    pub chats: Option<Vec<ChatItem>>,
    /// новые сообщения открытого чата
    pub msgs: Option<Vec<Message>>,
    /// панель открытого чата изменилась: (лот, ссылка)
    pub panel: Option<(String, String)>,
    /// изменились счётчики заказов
    pub counters_changed: bool,
}
use reqwest::blocking::{multipart, Client};
use reqwest::header::{HeaderMap, LOCATION, SET_COOKIE};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
/// Старая метка клиента кукой. Теперь FunPay просит заголовок FunPay-Client (см. CLIENT_HEADER),
/// а куку больше не отправляем, только вычищаем из сохранённых.
pub const CLIENT_COOKIE: (&str, &str) = ("fpt_client", "funpay-tools-desktop");
/// Заголовок FunPay-Client: название и версия программы.
pub const CLIENT_HEADER: &str = concat!("FunPayToolsDesktop/", env!("CARGO_PKG_VERSION"));
/// Список чатов целиком (пустой тег) раз в 10 минут, на всякий случай.
const BOOKMARKS_FULL_EVERY: Duration = Duration::from_secs(10 * 60);
pub const NOT_KNOWN: &str = "FunPay не принял golden_key. Проверьте, что скопировали его целиком. Если при входе на сайте FunPay просит код, войдите через браузер: там можно ввести код.";
/// Отправка ушла в FunPay, но ответа не было (тайм-аут, обрыв, 5xx), а проверить чат не удалось.
/// Такое сообщение повторно не отправляем.
pub const MAYBE_SENT: &str = "Не удалось проверить, дошло ли сообщение. Откройте чат и посмотрите";

pub fn is_maybe_sent(e: &str) -> bool {
    e.starts_with(MAYBE_SENT)
}

pub enum Body {
    None,
    Form(Vec<(String, String)>),
    Json(String),
    File { field: String, name: String, mime: String, bytes: Vec<u8>, extra: Vec<(String, String)> },
}

pub struct Resp {
    pub status: u16,
    pub text: String,
}

pub struct Fp {
    http: Client,
    /// прокси аккаунта: (адрес, строгий режим) и проверен ли он
    proxy: Option<(String, bool)>,
    proxy_ok: bool,
    proxy_block: Option<String>,
    /// писать запросы и ответы FunPay в журнал плагина
    pub trace: bool,
    pub gk: String,
    pub cookies: BTreeMap<String, String>,
    pub app: AppData,
    auth_at: Option<Instant>,
    /// аккаунт надо перепроверить через account/get перед следующим запросом
    need_recheck: bool,
    /// растущая пауза после неудачной проверки аккаунта (сеть, 429, 5xx)
    auth_fails: u32,
    auth_retry_at: Option<Instant>,
    auth_last_err: String,
    /// последний сбой запроса мог выполниться на сервере (тайм-аут, обрыв после отправки, 5xx)
    last_maybe: bool,
    /// последний отказ runner был из-за csrf (HTTP 400 и error)
    csrf_rejected: bool,
    pub cookies_dirty: bool,
    /// runner: тег и последний список чатов; без изменений FunPay объект не присылает
    bm_tag: String,
    bm_cache: Option<Vec<ChatItem>>,
    bm_full_at: Option<Instant>,
    /// теги chat_node по имени чата (users-1-2)
    node_tags: BTreeMap<String, String>,
    /// числовой id чата -> имя (users-1-2) из data-name списка чатов
    node_names: BTreeMap<String, String>,
    /// чаты, на которые runner ответил data: false: больше не запрашиваем
    dead_nodes: std::collections::BTreeSet<String>,
    /// orders_counters: тег и данные; None, пока не пришли
    oc_tag: String,
    oc_data: Option<String>,
    /// разделы своих лотов с профиля для поднятия (раз в 45 минут)
    raise_groups: Option<(Instant, Vec<parse::RaiseGroup>)>,
    /// лента событий: запрашивать ли events в runner, тег из последнего дочитанного чтения,
    /// тег, который ждёт чтения ленты, data: false от runner, пауза после ошибок
    pub events_on: bool,
    ev_tag: String,
    ev_pending: Option<String>,
    ev_dead: bool,
    ev_fails: u32,
    ev_retry_at: Option<Instant>,
}

/// Пауза аккаунта (бан или нерабочий ключ): общая для окна и плагинов, по golden_key.
/// Пока она идёт, ни одна функция не отправляет запросы на funpay.com.
struct Pause {
    until: Instant,
    reason: String,
    /// сколько раз подряд ключ не приняли: первая пауза короткая
    not_known: u32,
}

static PAUSES: once_cell::sync::Lazy<std::sync::Mutex<std::collections::HashMap<String, Pause>>> =
    once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Причина паузы, если она ещё идёт.
pub fn paused(gk: &str) -> Option<String> {
    let m = PAUSES.lock().unwrap();
    m.get(gk.trim()).filter(|p| Instant::now() < p.until).map(|p| p.reason.clone())
}

fn set_pause(gk: &str, secs: u64, reason: &str) {
    let mut m = PAUSES.lock().unwrap();
    let e = m.entry(gk.trim().to_string()).or_insert(Pause { until: Instant::now(), reason: String::new(), not_known: 0 });
    e.until = Instant::now() + Duration::from_secs(secs);
    e.reason = reason.to_string();
}

/// Снять паузу (новый вход, смена аккаунта, кнопка "Обновить").
pub fn clear_pause(gk: &str) {
    PAUSES.lock().unwrap().remove(gk.trim());
}

/// Пауза после неудачи: от 5 секунд с удвоением до 5 минут, с разбросом.
fn backoff(fails: u32) -> Duration {
    let base = (5u64 << fails.saturating_sub(1).min(6)).min(300);
    let spread = base * (rand::random::<u64>() % 21) / 100;
    Duration::from_secs(base + spread)
}

/// "error" в ответе FunPay: true, ненулевое число или непустая строка.
fn error_flag(v: &serde_json::Value) -> bool {
    match v.get("error") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(serde_json::Value::String(s)) => !s.trim().is_empty() && s != "0" && s != "false",
        _ => false,
    }
}

/// Баланс из account/get: "1 234,5 ₽".
fn fmt_balance(amount: &str, cur: &str) -> String {
    let v: f64 = amount.trim().replace(',', ".").parse().unwrap_or(0.0);
    let cents = (v.abs() * 100.0).round() as u64;
    let whole = (cents / 100).to_string();
    let mut g = String::new();
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            g.push(' ');
        }
        g.push(ch);
    }
    let frac = cents % 100;
    if frac != 0 {
        if frac % 10 == 0 { g.push_str(&format!(",{}", frac / 10)) } else { g.push_str(&format!(",{frac:02}")) }
    }
    let sign = match cur { "RUB" => "₽", "USD" => "$", "EUR" => "€", x => x };
    format!("{}{g} {sign}", if v < 0.0 { "-" } else { "" })
}

/// Связь оборвалась, но запрос мог уйти: всё, кроме ошибки соединения.
fn maybe_reached(e: &reqwest::Error) -> bool {
    !e.is_connect() && !e.is_builder()
}

enum AuthFail {
    Banned(String),
    NotKnown,
    Temp(String),
}

/// User-Agent браузера, через который вошли: FunPay видит те же куки с тем же браузером.
static UA_OVERRIDE: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

pub fn set_ua(ua: &str) {
    let ua = ua.trim();
    if ua.starts_with("Mozilla/") && ua.len() < 400 {
        *UA_OVERRIDE.write().unwrap() = ua.to_string();
    }
}

pub fn ua() -> String {
    let o = UA_OVERRIDE.read().unwrap();
    if o.is_empty() { UA.to_string() } else { o.clone() }
}

/// Чистим то, что вставили в поле ключа: кавычки, "golden_key=", пробелы, кусок строки кук.
pub fn clean_key(raw: &str) -> String {
    static RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r"golden_key\x22?\s*[=:]\s*\x22?([A-Za-z0-9]+)").unwrap());
    if let Some(c) = RE.captures(raw) {
        return c[1].to_string();
    }
    raw.trim().trim_matches(|c: char| c == '"' || c == '\'' || c == ';' || c.is_whitespace()).to_string()
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RaiseResult {
    pub game: String,
    pub title: String,
    pub nodes: Vec<String>,
    /// raised, wait или error
    pub status: String,
    /// через сколько секунд можно снова
    pub wait: i64,
    pub msg: String,
}

static RE_VALUE_ID: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r#"value="(\d+)""#).unwrap());
static RE_INPUT_TAG: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r#"<input\b[^>]*>"#).unwrap());
static RE_RAISE_BOX: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r#"<[^>]*class="[^"]*raise-box[^"]*"[^>]*>"#).unwrap());
static RE_DATA_GAME: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r#"data-game="(\d+)""#).unwrap());
static RE_DATA_NODE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r#"data-node="(\d+)""#).unwrap());

fn json_err(v: &serde_json::Value) -> bool {
    v.get("error").map(|e| e.as_bool().unwrap_or(false) || e.as_i64().unwrap_or(0) != 0).unwrap_or(false)
}

pub fn is_funpay_url(u: &str) -> bool {
    let Some(rest) = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")) else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase();
    let host = host.split('@').last().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    host == "funpay.com" || host.ends_with(".funpay.com")
}

fn is_wait_message(msg: &str) -> bool {
    let l = msg.to_lowercase();
    ["подождите", "please wait", "зачекайте", "почекайте"].iter().any(|w| l.contains(w))
}

/// "Подождите 15 минут." → секунды, как в Cardinal: минуты на одну меньше, часы на полчаса меньше.
pub fn parse_wait_seconds(msg: &str) -> i64 {
    let l = msg.to_lowercase();
    let n: Option<i64> = msg.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().ok();
    if l.contains("секунд") || l.contains("second") {
        n.unwrap_or(2)
    } else if l.contains("минут") || l.contains("хвилин") || l.contains("minute") {
        (n.unwrap_or(2) - 1).max(1) * 60
    } else if l.contains("час") || l.contains("годин") || l.contains("hour") {
        (((n.unwrap_or(1) as f64) - 0.5) * 3600.0).max(60.0) as i64
    } else {
        10
    }
}

/// Заполняет пустые поля формы чем угодно подходящим: список берёт первый вариант, текст и число "1".
/// force: поля, на которые пожаловался FunPay (их меняем, даже если что-то уже стоит).
fn fill_required(f: &mut crate::lots::Form, code: &str, force: &[String]) {
    for _ in 0..3 {
        let mut changed = false;
        let names: Vec<String> = f.fields.iter().map(|x| x.name.clone()).collect();
        for n in names {
            let Some(x) = f.get(&n).cloned() else { continue };
            if x.kind == "hidden" || x.kind == "checkbox" || !f.visible(&x) {
                continue;
            }
            let forced = force.iter().any(|k| *k == n || n.contains(&format!("[{k}]")));
            if !x.value.trim().is_empty() && !forced {
                continue;
            }
            let v = match x.kind.as_str() {
                "select" => x.options.iter().map(|o| o.0.clone()).find(|v| !v.is_empty() && *v != x.value).or_else(|| x.options.iter().map(|o| o.0.clone()).find(|v| !v.is_empty())),
                "textarea" => Some(code.to_string()),
                _ => Some("1".to_string()),
            };
            if let Some(v) = v {
                if v != x.value {
                    f.set(&n, &v);
                    changed = true;
                }
            }
        }
        // выбор в списке может открыть новые поля
        if !changed {
            break;
        }
    }
}

pub fn http_client(timeout: u64) -> Client {
    client_with(timeout, false, None).expect("http client")
}

/// Клиент для картинок и стикеров: идёт по редиректам (нужно для зеркал GitHub/CDN).
pub fn http_client_follow(timeout: u64) -> Client {
    client_with(timeout, true, None).expect("http client")
}

pub fn client_with(timeout: u64, follow: bool, proxy: Option<&str>) -> Result<Client, String> {
    let mut b = Client::builder()
        .redirect(if follow { reqwest::redirect::Policy::limited(5) } else { reqwest::redirect::Policy::none() })
        .timeout(Duration::from_secs(timeout))
        .connect_timeout(Duration::from_secs(12))
        .gzip(true)
        .brotli(true)
        .user_agent(ua());
    if let Some(p) = proxy {
        b = b.proxy(reqwest::Proxy::all(p).map_err(|e| format!("Прокси не принят: {e}"))?);
    }
    b.build().map_err(|e| e.to_string())
}

impl Fp {
    pub fn new(gk: &str, cookies: BTreeMap<String, String>) -> Self {
        let mut f = Self {
            http: http_client(30),
            proxy: None,
            proxy_ok: false,
            proxy_block: None,
            trace: false,
            gk: gk.trim().to_string(),
            cookies,
            app: AppData::default(),
            auth_at: None,
            need_recheck: false,
            auth_fails: 0,
            auth_retry_at: None,
            auth_last_err: String::new(),
            last_maybe: false,
            csrf_rejected: false,
            cookies_dirty: false,
            bm_tag: String::new(),
            bm_cache: None,
            bm_full_at: None,
            node_tags: BTreeMap::new(),
            node_names: BTreeMap::new(),
            dead_nodes: Default::default(),
            oc_tag: String::new(),
            oc_data: None,
            raise_groups: None,
            events_on: false,
            ev_tag: String::new(),
            ev_pending: None,
            ev_dead: false,
            ev_fails: 0,
            ev_retry_at: None,
        };
        f.reload_proxy();
        f
    }

    /// Берёт прокси из настроек аккаунта заново (после правки в настройках).
    pub fn reload_proxy(&mut self) {
        self.proxy = crate::proxy::for_key(&self.gk);
        self.proxy_ok = false;
        self.proxy_block = None;
        self.http = http_client(30);
        if let Some((url, strict)) = self.proxy.clone() {
            match client_with(30, false, Some(&url)) {
                Ok(c) => self.http = c,
                Err(e) if strict => self.proxy_block = Some(format!("Прокси аккаунта не подходит: {e}")),
                Err(e) => {
                    crate::log::write(&format!("прокси не подошёл, работаем напрямую: {e}"));
                    self.proxy = None;
                }
            }
        }
    }

    /// Перед входом проверяем прокси. В строгом режиме без него дальше не идём.
    pub fn proxy_gate(&mut self) -> Result<(), String> {
        if let Some(e) = &self.proxy_block {
            return Err(e.clone());
        }
        let Some((url, strict)) = self.proxy.clone() else { return Ok(()) };
        if self.proxy_ok {
            return Ok(());
        }
        match crate::proxy::check(&url) {
            Ok(info) => {
                crate::log::write(&format!("прокси аккаунта: {info}"));
                self.proxy_ok = true;
                Ok(())
            }
            Err(e) if strict => Err(format!("{e}. Аккаунт не запустится без прокси, пока он не заработает")),
            Err(e) => {
                crate::log::write(&format!("прокси не отвечает ({e}), работаем напрямую"));
                self.proxy = None;
                self.http = http_client(30);
                Ok(())
            }
        }
    }

    /// Для центра поддержки (support.funpay.com): клиент с прокси аккаунта, куки FunPay и их приём.
    pub fn raw_http(&self) -> &Client {
        &self.http
    }

    pub fn cookie_line(&self) -> String {
        self.cookie_header(false)
    }

    pub fn absorb(&mut self, headers: &HeaderMap) {
        self.capture(headers);
    }

    fn cookie_header(&self, no_session: bool) -> String {
        let mut s = format!("golden_key={}", self.gk);
        if !self.cookies.contains_key("cookie_prefs") {
            s.push_str("; cookie_prefs=1");
        }
        for (k, v) in &self.cookies {
            if k == "golden_key" || (no_session && k == "PHPSESSID") || k == CLIENT_COOKIE.0 {
                continue;
            }
            s.push_str(&format!("; {k}={v}"));
        }
        s
    }

    fn capture(&mut self, headers: &HeaderMap) {
        for v in headers.get_all(SET_COOKIE) {
            let Ok(raw) = v.to_str() else { continue };
            let first = raw.split(';').next().unwrap_or("");
            let Some((name, value)) = first.split_once('=') else { continue };
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() || name == "golden_key" {
                continue;
            }
            let lower = raw.to_ascii_lowercase();
            let expired = value.is_empty() || value == "deleted" || lower.contains("max-age=0") || lower.contains("expires=thu, 01-jan-1970");
            if expired {
                if self.cookies.remove(name).is_some() {
                    self.cookies_dirty = true;
                }
            } else if self.cookies.get(name).map(|x| x.as_str()) != Some(value) {
                self.cookies.insert(name.to_string(), value.to_string());
                self.cookies_dirty = true;
            }
        }
    }

    fn once(&mut self, post: bool, url: &str, body: &Body, xhr: bool, no_session: bool) -> Result<Resp, String> {
        if let Some(r) = paused(&self.gk) {
            return Err(r);
        }
        self.last_maybe = false;
        let mut url = url.to_string();
        let mut post = post;
        for _ in 0..6 {
            let mut rb = if post { self.http.post(&url) } else { self.http.get(&url) };
            rb = rb
                .header("Cookie", self.cookie_header(no_session))
                .header("FunPay-Client", CLIENT_HEADER)
                .header("Accept-Language", "ru-RU,ru;q=0.9,en;q=0.8");
            if xhr {
                rb = rb
                    .header("X-Requested-With", "XMLHttpRequest")
                    .header("Accept", "application/json, text/javascript, */*; q=0.01")
                    .header("Origin", "https://funpay.com")
                    .header("Referer", "https://funpay.com/chat/");
            }
            if post {
                rb = match body {
                    Body::None => rb,
                    Body::Form(f) => rb.form(f),
                    Body::Json(j) => rb.header("Content-Type", "application/json").body(j.clone()),
                    Body::File { field, name, mime, bytes, extra } => {
                        let part = multipart::Part::bytes(bytes.clone())
                            .file_name(name.clone())
                            .mime_str(mime)
                            .map_err(|e| e.to_string())?;
                        let mut form = multipart::Form::new().part(field.clone(), part);
                        for (k, v) in extra {
                            form = form.text(k.clone(), v.clone());
                        }
                        rb.multipart(form)
                    }
                };
            }
            let resp = match rb.send() {
                Ok(r) => r,
                Err(e) => {
                    self.last_maybe = post && maybe_reached(&e);
                    let e = net_err(e);
                    self.trace_line(if post { "POST" } else { "GET" }, &url, None, &e);
                    return Err(e);
                }
            };
            self.capture(resp.headers());
            let status = resp.status().as_u16();
            if (300..400).contains(&status) {
                if let Some(loc) = resp.headers().get(LOCATION).and_then(|l| l.to_str().ok()) {
                    self.trace_line(if post { "POST" } else { "GET" }, &url, Some(status), "перенаправление");
                    url = if loc.starts_with("http") { loc.to_string() } else { parse::abs_url(loc) };
                    post = false;
                    continue;
                }
            }
            let text = match resp.text() {
                Ok(t) => t,
                Err(e) => {
                    self.last_maybe = post;
                    return Err(net_err(e));
                }
            };
            self.trace_line(if post { "POST" } else { "GET" }, &url, Some(status), &text);
            return Ok(Resp { status, text });
        }
        Err("Слишком много перенаправлений".into())
    }

    /// Запрос и ответ FunPay одной строкой в журнал плагина. Куки и csrf сюда не попадают.
    fn trace_line(&self, method: &str, url: &str, status: Option<u16>, body: &str) {
        if !self.trace {
            return;
        }
        let path = url.strip_prefix("https://funpay.com").unwrap_or(url);
        let path = if path.len() > 90 { format!("{}…", path.chars().take(90).collect::<String>()) } else { path.to_string() };
        let Some(code) = status else {
            crate::plugins::trace(&format!("FunPay {method} {path} → нет ответа: {body}"));
            return;
        };
        let t = body.trim_start();
        let what = if t.starts_with('{') || t.starts_with('[') {
            // json ответа коротко, без токенов
            let mut v: serde_json::Value = serde_json::from_str(t).unwrap_or(serde_json::Value::Null);
            if let Some(o) = v.as_object_mut() {
                for k in ["csrf_token", "csrf-token", "token"] {
                    o.remove(k);
                }
            }
            let j = if v.is_null() { t.to_string() } else { v.to_string() };
            if j.chars().count() > 220 { format!("{}…", j.chars().take(220).collect::<String>()) } else { j }
        } else if body == "перенаправление" {
            body.to_string()
        } else if t.is_empty() {
            "пустой ответ".to_string()
        } else {
            format!("страница, {} КБ", (body.len() + 1023) / 1024)
        };
        crate::plugins::trace(&format!("FunPay {method} {path} → {code} {what}"));
    }

    /// Запрос с повтором при 428 (нет golden_seal): обновляем печать и пробуем ещё раз.
    pub fn request(&mut self, post: bool, url: &str, body: Body, xhr: bool) -> Result<Resp, String> {
        let r = self.once(post, url, &body, xhr, false)?;
        if r.status == 428 {
            self.refresh_seal();
            let r2 = self.once(post, url, &body, xhr, false)?;
            if r2.status == 428 {
                return Err("FunPay требует повторный вход (428). Войдите на сайте и обновите golden_key.".into());
            }
            return Ok(r2);
        }
        Ok(r)
    }

    fn refresh_seal(&mut self) {
        let uid = if self.app.user_id.is_empty() { "0".to_string() } else { self.app.user_id.clone() };
        let tag: String = (0..8).map(|_| "0123456789abcdef".as_bytes()[rand::random::<usize>() % 16] as char).collect();
        let objects = format!(r#"[{{"type":"chat_counter","id":"{uid}","tag":"{tag}","data":false}}]"#);
        let _ = self.once(
            true,
            "https://funpay.com/runner/",
            &Body::Form(vec![("objects".into(), objects), ("request".into(), "false".into())]),
            true,
            false,
        );
    }

    pub fn is_authed(&self) -> bool {
        !self.app.csrf.is_empty() && self.app.user_id != "0" && !self.app.user_id.is_empty()
    }

    /// Данные аккаунта (csrf, userId, ник, аватар, баланс, бан) из GET /api/account/get.
    /// Повторно проверяем только при отказе запроса, смене ключа или после паузы, а не по таймеру.
    pub fn ensure_auth(&mut self, force: bool) -> Result<(), String> {
        self.proxy_gate()?;
        if let Some(r) = paused(&self.gk) {
            self.need_recheck = true;
            return Err(r);
        }
        if !force && !self.need_recheck && self.is_authed() {
            return Ok(());
        }
        if self.gk.is_empty() {
            return Err("Нет golden_key".into());
        }
        if !force {
            if let Some(t) = self.auth_retry_at {
                if Instant::now() < t {
                    return Err(self.auth_last_err.clone());
                }
            }
        }
        // Сначала уже открытая сессия (после входа через браузер в ней пройдена проверка кодом),
        // если FunPay её не узнал, один раз пробуем новую сессию по golden_key.
        let has_session = self.cookies.contains_key("PHPSESSID");
        let mut res = self.load_account(false);
        if matches!(res, Err(AuthFail::NotKnown)) && has_session {
            res = self.load_account(true);
        }
        match res {
            Ok(d) => {
                self.app = d;
                self.auth_at = Some(Instant::now());
                self.need_recheck = false;
                self.auth_fails = 0;
                self.auth_retry_at = None;
                if let Some(p) = PAUSES.lock().unwrap().get_mut(self.gk.trim()) {
                    p.not_known = 0;
                }
                Ok(())
            }
            Err(AuthFail::Banned(reason)) => {
                let msg = format!("Аккаунт заблокирован: {reason}");
                crate::log::write(&format!("аккаунт заблокирован, пауза 20 минут: {reason}"));
                set_pause(&self.gk, 20 * 60, &msg);
                self.need_recheck = true;
                Err(msg)
            }
            Err(AuthFail::NotKnown) => {
                // разовый сбой не повод молчать долго: первая пауза 2 минуты, дальше 20
                let n = {
                    let mut m = PAUSES.lock().unwrap();
                    let e = m.entry(self.gk.trim().to_string()).or_insert(Pause { until: Instant::now(), reason: String::new(), not_known: 0 });
                    e.not_known += 1;
                    e.not_known
                };
                set_pause(&self.gk, if n >= 2 { 20 * 60 } else { 2 * 60 }, NOT_KNOWN);
                self.need_recheck = true;
                Err(NOT_KNOWN.into())
            }
            Err(AuthFail::Temp(e)) => {
                self.auth_fails += 1;
                self.auth_retry_at = Some(Instant::now() + backoff(self.auth_fails));
                self.auth_last_err = e.clone();
                Err(e)
            }
        }
    }

    /// Один запрос account/get (и повтор после печати 428). no_session: без старой PHPSESSID.
    fn load_account(&mut self, no_session: bool) -> Result<AppData, AuthFail> {
        if no_session && self.cookies.remove("PHPSESSID").is_some() {
            self.cookies_dirty = true;
        }
        let url = "https://funpay.com/api/account/get";
        let mut r = self.once(false, url, &Body::None, true, no_session).map_err(AuthFail::Temp)?;
        if r.status == 428 {
            self.refresh_seal();
            r = self.once(false, url, &Body::None, true, no_session).map_err(AuthFail::Temp)?;
        }
        if r.status == 401 || r.status == 403 {
            crate::log::write(&format!("вход: FunPay не узнал ключ ({} сессия, HTTP {})", if no_session { "новая" } else { "старая" }, r.status));
            return Err(AuthFail::NotKnown);
        }
        if r.status == 429 || r.status >= 500 {
            return Err(AuthFail::Temp(format!("FunPay не ответил (HTTP {})", r.status)));
        }
        if is_cloudflare(&r.text) {
            return Err(AuthFail::Temp("FunPay временно закрыт защитой Cloudflare".into()));
        }
        let v: serde_json::Value = match serde_json::from_str(&r.text) {
            Ok(v) => v,
            // адрес API не ответил JSON: разово читаем главную, как раньше
            Err(_) => return self.load_main(no_session),
        };
        let Some(d) = v.get("data").filter(|d| d.is_object()) else {
            return Err(AuthFail::Temp(format!("Не удалось прочитать данные аккаунта (HTTP {})", r.status)));
        };
        let uid = match d.get("user_id") {
            Some(serde_json::Value::Number(n)) => n.to_string(),
            Some(serde_json::Value::String(x)) => x.clone(),
            _ => String::new(),
        };
        if uid.is_empty() || uid == "0" {
            return Err(AuthFail::NotKnown);
        }
        if d.get("banned").and_then(|b| b.as_bool()).unwrap_or(false) {
            let ban = d.get("ban");
            let mut reason = ban.and_then(|b| b.get("comment")).and_then(|c| c.as_str()).filter(|c| !c.trim().is_empty()).map(|c| c.trim().to_string()).unwrap_or_else(|| "администрацией FunPay".into());
            if let Some(exp) = ban.and_then(|b| b.get("expires_at")).and_then(|e| e.as_str()) {
                if let Ok(t) = chrono::DateTime::parse_from_rfc3339(exp) {
                    reason.push_str(&format!(", до {}", t.with_timezone(&chrono::Local).format("%d.%m.%Y %H:%M")));
                }
            }
            return Err(AuthFail::Banned(reason));
        }
        let csrf = d.pointer("/session/csrf_token").and_then(|c| c.as_str()).unwrap_or("").to_string();
        if csrf.is_empty() {
            return Err(AuthFail::Temp("FunPay не прислал csrf".into()));
        }
        let avatar = d
            .get("avatar")
            .and_then(|a| a.get("large_url").and_then(|u| u.as_str()).filter(|u| !u.is_empty()).or_else(|| a.get("small_url").and_then(|u| u.as_str())))
            .unwrap_or("")
            .to_string();
        let cur = d.get("currency").and_then(|c| c.as_str()).unwrap_or("RUB").to_string();
        let balance = d
            .pointer(&format!("/balances/{cur}/amount"))
            .and_then(|a| a.as_str().map(|x| x.to_string()).or_else(|| a.as_f64().map(|f| f.to_string())))
            .map(|a| fmt_balance(&a, &cur))
            .unwrap_or_default();
        Ok(AppData { csrf, user_id: uid, username: d.get("username").and_then(|u| u.as_str()).unwrap_or("").to_string(), avatar, balance, blocked: None })
    }

    /// Запасной путь: данные аккаунта с главной страницы.
    fn load_main(&mut self, no_session: bool) -> Result<AppData, AuthFail> {
        let r = self.once(false, "https://funpay.com/", &Body::None, false, no_session).map_err(AuthFail::Temp)?;
        let Some(d) = parse::parse_main(&r.text) else {
            return Err(AuthFail::Temp(format!("Не удалось прочитать страницу FunPay (HTTP {})", r.status)));
        };
        if let Some(reason) = d.blocked.clone() {
            return Err(AuthFail::Banned(reason));
        }
        if d.user_id == "0" || d.user_id.is_empty() || d.username.is_empty() {
            return Err(AuthFail::NotKnown);
        }
        Ok(d)
    }

    /// Запрос runner. Неудача: HTTP 400 и выше, "error" в ответе или не JSON.
    /// Отказ из-за csrf (HTTP 400 и error) сбрасывает csrf, остальное его не трогает.
    pub fn runner(&mut self, objects: &str, request: &str) -> Result<serde_json::Value, String> {
        self.ensure_auth(false)?;
        self.csrf_rejected = false;
        let body = Body::Form(vec![
            ("objects".into(), objects.to_string()),
            ("request".into(), request.to_string()),
            ("csrf_token".into(), self.app.csrf.clone()),
        ]);
        let r = self.request(true, "https://funpay.com/runner/", body, true)?;
        if r.text.contains("account-blocked-box") {
            self.need_recheck = true;
            return Err("Аккаунт заблокирован администрацией FunPay".into());
        }
        let maybe = r.status >= 500;
        let v: serde_json::Value = match serde_json::from_str(&r.text) {
            Ok(v) => v,
            Err(_) => {
                self.last_maybe = maybe || r.status < 400;
                return Err(format!("FunPay ответил не JSON (HTTP {})", r.status));
            }
        };
        let flag = error_flag(&v);
        if r.status >= 400 || flag {
            self.last_maybe = maybe;
            if r.status == 400 && flag {
                self.csrf_rejected = true;
                self.app.csrf.clear();
            }
            let msg = v.get("msg").and_then(|m| m.as_str()).filter(|m| !m.trim().is_empty()).map(|m| m.to_string());
            return Err(msg.unwrap_or_else(|| format!("FunPay отказал (HTTP {})", r.status)));
        }
        Ok(v)
    }

    /// Тег списка чатов для следующего запроса: сохранённый, либо пустой (нет кэша или пора обновить целиком).
    fn bm_tag_to_send(&mut self) -> String {
        let stale = self.bm_full_at.map(|t| t.elapsed() > BOOKMARKS_FULL_EVERY).unwrap_or(true);
        if self.bm_cache.is_none() || stale { String::new() } else { self.bm_tag.clone() }
    }

    /// Имя чата для chat_node: users-1-2 из списка чатов, если оно известно, иначе как есть.
    fn node_key(&self, node: &str) -> String {
        self.node_names.get(node).cloned().unwrap_or_else(|| node.to_string())
    }

    /// Тег чата по имени (users-1-2, flood, game-…).
    fn node_tag(&self, node: &str) -> String {
        self.node_tags.get(node).cloned().unwrap_or_default()
    }

    /// Ответ runner на chat_node: запоминаем тег, а чат с data: false больше не запрашиваем.
    fn take_node(&mut self, node: &str, o: &serde_json::Value) {
        match o.get("data") {
            Some(serde_json::Value::Bool(false)) => {
                self.node_tags.remove(node);
                self.dead_nodes.insert(node.to_string());
            }
            Some(d) if d.is_object() => {
                if let Some(t) = o.get("tag").and_then(|t| t.as_str()) {
                    self.node_tags.insert(node.to_string(), t.to_string());
                }
            }
            _ => {}
        }
    }

    /// orders_counters: Some(true), если счётчики заказов изменились с прошлого ответа.
    fn take_counters(&mut self, v: &serde_json::Value, uid: &str) -> bool {
        let Some(arr) = v.get("objects").and_then(|o| o.as_array()) else { return false };
        for o in arr {
            if o.get("type").and_then(|t| t.as_str()) != Some("orders_counters") { continue; }
            let id = o.get("id").map(|i| i.as_str().map(|x| x.to_string()).unwrap_or_else(|| i.to_string())).unwrap_or_default();
            if id != uid { continue; }
            match o.get("data") {
                Some(serde_json::Value::Bool(false)) => {
                    self.oc_tag.clear();
                    self.oc_data = None;
                    self.need_recheck = true;
                }
                Some(d) => {
                    self.oc_tag = o.get("tag").and_then(|t| t.as_str()).unwrap_or("").to_string();
                    let s = d.to_string();
                    let changed = self.oc_data.as_ref().map(|x| *x != s).unwrap_or(false);
                    self.oc_data = Some(s);
                    return changed;
                }
                None => {}
            }
        }
        false
    }

    /// Разбор chat_bookmarks из ответа runner: Some(список), если пришёл новый; None, если без изменений.
    /// Err, если список недоступен в этой сессии (data: false).
    fn take_bookmarks(&mut self, v: &serde_json::Value, uid: &str, sent_full: bool) -> Result<Option<Vec<ChatItem>>, String> {
        let Some(arr) = v.get("objects").and_then(|o| o.as_array()) else { return Ok(None) };
        for o in arr {
            if o.get("type").and_then(|t| t.as_str()) != Some("chat_bookmarks") { continue; }
            let id = o.get("id").map(|i| i.as_str().map(|x| x.to_string()).unwrap_or_else(|| i.to_string())).unwrap_or_default();
            if id != uid { continue; }
            if o.get("data").map(|d| d == &serde_json::Value::Bool(false)).unwrap_or(false) {
                self.bm_tag.clear();
                self.bm_cache = None;
                // сессия не действует или бан: перед следующим запросом проверим account/get
                self.need_recheck = true;
                return Err("FunPay: список чатов недоступен, сессия не действует".into());
            }
            if let Some(html) = o.pointer("/data/html").and_then(|h| h.as_str()) {
                let list = parse::parse_bookmarks(html);
                for (id, name) in parse::bookmark_names(html) {
                    self.node_names.insert(id, name);
                }
                self.bm_tag = o.get("tag").and_then(|t| t.as_str()).unwrap_or("").to_string();
                self.bm_cache = Some(list.clone());
                if sent_full { self.bm_full_at = Some(Instant::now()); }
                return Ok(Some(list));
            }
        }
        Ok(None)
    }

    /// runner с одним повтором, только если FunPay отклонил csrf.
    /// При сетевых ошибках, 429 и 5xx не повторяем: паузу делает вызывающий.
    fn runner_csrf_retry(&mut self, objects: &str, request: &str) -> Result<serde_json::Value, String> {
        match self.runner(objects, request) {
            Ok(v) => Ok(v),
            Err(_) if self.csrf_rejected => {
                self.ensure_auth(true)?;
                self.runner(objects, request)
            }
            Err(e) => Err(e),
        }
    }

    pub fn bookmarks(&mut self) -> Result<Vec<ChatItem>, String> {
        let uid = self.ensure_auth(false).map(|_| self.app.user_id.clone())?;
        let tag = self.bm_tag_to_send();
        let objects = format!(r#"[{{"type":"chat_bookmarks","id":"{uid}","tag":"{tag}","data":false}}]"#);
        let v = self.runner_csrf_retry(&objects, "false")?;
        match self.take_bookmarks(&v, &uid, tag.is_empty())? {
            Some(list) => Ok(list),
            None => Ok(self.bm_cache.clone().unwrap_or_default()),
        }
    }

    /// Один запрос runner, как делает сам сайт: список чатов, счётчики заказов, новые сообщения
    /// открытого чата и его панель ("Смотрит лот").
    pub fn poll(&mut self, open: Option<(&str, u64)>, panel: Option<&mut ChatPanel>, ctx: &mut AuthorCtx) -> Result<PollOut, String> {
        self.ensure_auth(false)?;
        let uid = self.app.user_id.clone();
        let bm_tag = self.bm_tag_to_send();
        let oc_tag = if self.oc_data.is_some() { self.oc_tag.clone() } else { String::new() };
        let mut objs = vec![
            format!(r#"{{"type":"chat_bookmarks","id":"{uid}","tag":"{bm_tag}","data":false}}"#),
            format!(r#"{{"type":"orders_counters","id":"{uid}","tag":"{oc_tag}","data":false}}"#),
        ];
        if self.events_on && !self.ev_dead {
            // при старте пустой тег, дальше тег из последнего дочитанного чтения ленты
            objs.push(serde_json::json!({ "type": "events", "id": uid, "tag": self.ev_tag }).to_string());
        }
        let open_key = open.map(|(node, _)| self.node_key(node)).filter(|k| !self.dead_nodes.contains(k));
        if let (Some((_, last)), Some(node)) = (open, open_key.as_deref()) {
            let tag = self.node_tag(node);
            objs.push(format!(
                r#"{{"type":"chat_node","id":"{node}","tag":"{tag}","data":{{"node":"{node}","last_message":{last},"content":""}}}}"#
            ));
        }
        let mut panel = panel;
        if let Some(p) = panel.as_deref() {
            if !p.kind.is_empty() && !p.id.is_empty() {
                objs.push(serde_json::json!({ "type": p.kind, "id": p.id, "tag": p.tag, "data": false }).to_string());
            }
        }
        let objects = format!("[{}]", objs.join(","));
        let v = self.runner_csrf_retry(&objects, "false")?;
        let mut out = PollOut { chats: self.take_bookmarks(&v, &uid, bm_tag.is_empty())?, counters_changed: self.take_counters(&v, &uid), ..Default::default() };
        if let Some(arr) = v.get("objects").and_then(|o| o.as_array()) {
            for o in arr {
                let ty = o.get("type").and_then(|t| t.as_str()).unwrap_or("");
                let id = o.get("id").map(|i| i.as_str().map(|x| x.to_string()).unwrap_or_else(|| i.to_string())).unwrap_or_default();
                if ty == "events" && id == uid {
                    match o.get("data") {
                        // лента недоступна в этой сессии: больше не запрашиваем, аккаунт перепроверим
                        Some(serde_json::Value::Bool(false)) => {
                            self.ev_dead = true;
                            self.ev_tag.clear();
                            self.ev_pending = None;
                            self.need_recheck = true;
                        }
                        // новые события; пока прошлое чтение не закончено, тег не трогаем
                        Some(serde_json::Value::Bool(true)) if self.ev_pending.is_none() => {
                            self.ev_pending = Some(o.get("tag").and_then(|t| t.as_str()).unwrap_or("").to_string());
                        }
                        _ => {}
                    }
                } else if ty == "chat_node" {
                    let Some(node) = open_key.clone() else { continue };
                    if id != node { continue; }
                    self.take_node(&node, o);
                    if let Some(m) = o.pointer("/data/messages") {
                        let mut list = parse::parse_messages_json(m, ctx, now_msk());
                        if let Some((_, last)) = open {
                            list.retain(|x| x.id > last);
                        }
                        out.msgs = Some(list);
                    }
                } else if let Some(p) = panel.as_deref_mut() {
                    if ty == p.kind && id == p.id {
                        match o.get("data") {
                            Some(serde_json::Value::Bool(false)) => p.kind.clear(),
                            Some(d) => {
                                p.tag = o.get("tag").and_then(|t| t.as_str()).unwrap_or("").to_string();
                                let html = d.get("html").and_then(|h| h.as_str()).or_else(|| d.as_str()).unwrap_or("");
                                out.panel = Some(parse::parse_chat_panel(html));
                            }
                            None => {}
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn chat_page(&mut self, node: &str, ctx: &mut AuthorCtx) -> Result<ChatPage, String> {
        self.ensure_auth(false)?;
        let r = self.request(false, &format!("https://funpay.com/chat/?node={node}"), Body::None, false)?;
        if r.status >= 400 {
            return Err(format!("Чат не открылся (HTTP {})", r.status));
        }
        Ok(parse::parse_chat_page(&r.text, ctx, now_msk()))
    }

    /// Сообщения до `before` (или последние 100, если before = None). Возвращает (сообщения, есть ли ещё).
    pub fn history(&mut self, node: &str, before: Option<u64>, ctx: &mut AuthorCtx) -> Result<(Vec<Message>, bool, String), String> {
        let last = before.map(|b| b.to_string()).unwrap_or_else(|| "99999999999999".into());
        let url = format!("https://funpay.com/chat/history?node={node}&last_message={last}");
        let r = self.request(false, &url, Body::None, true)?;
        let v: serde_json::Value = serde_json::from_str(&r.text).map_err(|_| format!("История не загрузилась (HTTP {})", r.status))?;
        let chat = v.get("chat").ok_or("История не загрузилась")?;
        let name = chat.pointer("/node/name").and_then(|n| n.as_str()).unwrap_or(node).to_string();
        let more = chat.get("hasHistory").and_then(|h| h.as_bool()).unwrap_or(false);
        let msgs = parse::parse_messages_json(chat.get("messages").unwrap_or(&serde_json::Value::Null), ctx, now_msk());
        Ok((msgs, more, name))
    }

    /// Новые сообщения после last_id через runner (заодно отмечает чат прочитанным).
    pub fn poll_node(&mut self, node: &str, last_id: u64, ctx: &mut AuthorCtx) -> Result<Vec<Message>, String> {
        let last = last_id as i64;
        let key = self.node_key(node);
        let node = key.as_str();
        if self.dead_nodes.contains(node) {
            return Err("Этот чат недоступен".into());
        }
        let tag = self.node_tag(node);
        let objects = format!(
            r#"[{{"type":"chat_node","id":"{node}","tag":"{tag}","data":{{"node":"{node}","last_message":{last},"content":""}}}}]"#
        );
        let v = self.runner(&objects, "false")?;
        let mut out = Vec::new();
        if let Some(objs) = v.get("objects").and_then(|o| o.as_array()) {
            for o in objs {
                if o.get("type").and_then(|t| t.as_str()) == Some("chat_node") {
                    self.take_node(node, o);
                    if let Some(m) = o.pointer("/data/messages") {
                        out = parse::parse_messages_json(m, ctx, now_msk());
                    }
                }
            }
        }
        out.retain(|m| m.id > last_id);
        Ok(out)
    }

    /// Отправка сообщения. Если ответа нет (тайм-аут, обрыв, 5xx), сначала смотрим последние сообщения
    /// чата и отправляем ещё раз, только если сообщения там точно нет. После 429 один повтор с паузой.
    pub fn send_message(&mut self, node: &str, text: &str, image_id: Option<&str>) -> Result<(), String> {
        let first = self.post_message(node, text, image_id);
        let e = match first {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if self.last_maybe {
            std::thread::sleep(Duration::from_secs(3));
            return match (image_id, self.message_arrived(node, text)) {
                (_, Some(true)) => Ok(()),
                (None, Some(false)) => match self.post_message(node, text, None) {
                    Ok(()) => Ok(()),
                    Err(_) if self.last_maybe => Err(MAYBE_SENT.into()),
                    Err(e2) => Err(e2),
                },
                _ => Err(MAYBE_SENT.into()),
            };
        }
        if e.contains("HTTP 429") {
            std::thread::sleep(Duration::from_secs(6 + rand::random::<u64>() % 4));
            return self.post_message(node, text, image_id).map_err(|e2| if self.last_maybe { MAYBE_SENT.into() } else { e2 });
        }
        Err(e)
    }

    fn post_message(&mut self, node: &str, text: &str, image_id: Option<&str>) -> Result<(), String> {
        let mut data = serde_json::json!({ "node": node, "last_message": -1 });
        match image_id {
            Some(id) => {
                data["image_id"] = serde_json::Value::String(id.to_string());
                data["content"] = serde_json::Value::String(String::new());
            }
            None => data["content"] = serde_json::Value::String(text.to_string()),
        }
        let request = serde_json::json!({ "action": "chat_message", "data": data }).to_string();
        let v = self.runner_csrf_retry("[]", &request)?;
        match runner_send_error(&v) {
            Some(e) => {
                let s = v.to_string();
                crate::log::write(&format!(
                    "отправка {} в {node} не прошла: {e}; ответ: {}",
                    if image_id.is_some() { "картинки" } else { "текста" },
                    s.chars().take(300).collect::<String>()
                ));
                Err(e)
            }
            None => Ok(()),
        }
    }

    /// Есть ли среди последних сообщений чата наше с этим текстом. None: проверить не удалось.
    fn message_arrived(&mut self, node: &str, text: &str) -> Option<bool> {
        let norm = |t: &str| crate::fpt::strip(t).split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let want: String = norm(text).chars().take(100).collect();
        let me = self.app.user_id.clone();
        let mut ctx = AuthorCtx::default();
        let (msgs, _, _) = self.history(node, None, &mut ctx).ok()?;
        let tail = msgs.iter().rev().take(15);
        let mut found = false;
        for m in tail {
            if m.author_id == me && !want.is_empty() && norm(&m.text).contains(&want) {
                found = true;
                break;
            }
        }
        Some(found)
    }

    pub fn upload_chat_image(&mut self, bytes: Vec<u8>, name: &str, mime: &str) -> Result<String, String> {
        self.ensure_auth(false)?;
        let body = Body::File {
            field: "file".into(),
            name: name.into(),
            mime: mime.into(),
            bytes,
            extra: vec![("file_id".into(), "0".into())],
        };
        let r = self.request(true, "https://funpay.com/file/addChatImage", body, true)?;
        let v: serde_json::Value = match serde_json::from_str(&r.text) {
            Ok(v) => v,
            Err(_) => {
                crate::log::write(&format!("addChatImage HTTP {} не JSON: {}", r.status, r.text.chars().take(300).collect::<String>()));
                return Err(format!("Картинка не загрузилась (HTTP {})", r.status));
            }
        };
        // как в мобильном приложении: fileId, а если его нет, то url
        for key in ["fileId", "url"] {
            if let Some(id) = v.get(key) {
                let id = match id {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Null => continue,
                    other => other.to_string(),
                };
                if !id.is_empty() {
                    return Ok(id);
                }
            }
        }
        crate::log::write(&format!("addChatImage отказ: {}", r.text.chars().take(300).collect::<String>()));
        Err(v.get("msg").and_then(|m| m.as_str()).unwrap_or("FunPay не принял картинку").to_string())
    }

    pub fn upload_avatar(&mut self, png: Vec<u8>) -> Result<(), String> {
        self.ensure_auth(false)?;
        let body = Body::File {
            field: "file".into(),
            name: "avatar.png".into(),
            mime: "image/png".into(),
            bytes: png,
            extra: vec![("file_id".into(), "0".into())],
        };
        let r = self.request(true, "https://funpay.com/file/avatar", body, true)?;
        if r.status >= 400 {
            return Err(format!("FunPay не принял аватарку (HTTP {})", r.status));
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&r.text) {
            if v.get("error").and_then(|e| e.as_bool()).unwrap_or(false) {
                return Err(v.get("msg").and_then(|m| m.as_str()).unwrap_or("FunPay не принял аватарку").to_string());
            }
        }
        Ok(())
    }

    pub fn profile(&mut self, user_id: &str) -> Result<parse::Profile, String> {
        self.ensure_auth(false)?;
        let r = self.request(false, &format!("https://funpay.com/users/{user_id}/"), Body::None, false)?;
        if r.status >= 400 {
            return Err(format!("Профиль не открылся (HTTP {})", r.status));
        }
        Ok(parse::parse_profile(&r.text, user_id))
    }

    pub fn more_reviews(&mut self, user_id: &str, cont: &str) -> Result<(Vec<parse::Review>, String), String> {
        self.ensure_auth(false)?;
        let body = Body::Form(vec![("user_id".into(), user_id.into()), ("continue".into(), cont.into()), ("filter".into(), String::new())]);
        let r = self.request(true, "https://funpay.com/users/reviews", body, true)?;
        let doc = scraper::Html::parse_document(&r.text);
        Ok((parse::parse_reviews(&doc), parse::parse_continue(&doc)))
    }

    pub fn order(&mut self, id: &str) -> Result<parse::Order, String> {
        self.ensure_auth(false)?;
        let r = self.request(false, &format!("https://funpay.com/orders/{id}/"), Body::None, false)?;
        if r.status >= 400 {
            return Err(format!("Заказ не открылся (HTTP {})", r.status));
        }
        let mut o = parse::parse_order(&r.text);
        if o.id.is_empty() {
            o.id = id.to_string();
        }
        Ok(o)
    }

    fn post_form(&mut self, url: &str, mut fields: Vec<(String, String)>) -> Result<serde_json::Value, String> {
        self.ensure_auth(false)?;
        fields.push(("csrf_token".into(), self.app.csrf.clone()));
        let r = self.request(true, url, Body::Form(fields), true)?;
        if r.status >= 400 {
            return Err(format!("FunPay ответил ошибкой (HTTP {})", r.status));
        }
        let v: serde_json::Value = serde_json::from_str(&r.text).unwrap_or(serde_json::Value::Null);
        if v.get("error").map(|e| e.as_bool().unwrap_or(false) || e.as_i64().unwrap_or(0) != 0).unwrap_or(false) {
            return Err(v.get("msg").and_then(|m| m.as_str()).unwrap_or("FunPay не выполнил действие").to_string());
        }
        Ok(v)
    }

    pub fn refund(&mut self, id: &str) -> Result<(), String> {
        self.post_form("https://funpay.com/orders/refund", vec![("id".into(), id.into())]).map(|_| ())
    }

    pub fn confirm_order(&mut self, id: &str) -> Result<(), String> {
        self.post_form("https://funpay.com/orders/complete", vec![("id".into(), id.into())]).map(|_| ())
    }

    pub fn review(&mut self, id: &str, text: &str, rating: i32) -> Result<(), String> {
        let uid = self.app.user_id.clone();
        self.post_form(
            "https://funpay.com/orders/review",
            vec![("orderId".into(), id.into()), ("text".into(), text.into()), ("rating".into(), rating.to_string()), ("authorId".into(), uid)],
        )
        .map(|_| ())
    }

    pub fn review_delete(&mut self, id: &str) -> Result<(), String> {
        let uid = self.app.user_id.clone();
        self.post_form("https://funpay.com/orders/reviewDelete", vec![("orderId".into(), id.into()), ("authorId".into(), uid)]).map(|_| ())
    }

    /// Пометить чат прочитанным: открыть его в runner с last_message = -1.
    pub fn mark_read(&mut self, node: &str) -> Result<(), String> {
        let objects = format!(r#"[{{"type":"chat_node","id":"{node}","tag":"","data":{{"node":"{node}","last_message":0,"content":""}}}}]"#);
        self.runner(&objects, "false").map(|_| ())
    }

    /// Все куки для встроенного браузера.
    pub fn all_cookies(&self) -> Vec<(String, String)> {
        let mut v = vec![("golden_key".to_string(), self.gk.clone())];
        for (k, val) in &self.cookies {
            if k != "golden_key" {
                v.push((k.clone(), val.clone()));
            }
        }
        v
    }

    /// Продажи (sales=true) или покупки. Первая страница обычным GET, дальше POST с continue.
    pub fn trade_page(&mut self, sales: bool, state: &str, cont: &str) -> Result<(Vec<crate::money::TradeItem>, String), String> {
        self.ensure_auth(false)?;
        let base = if sales { "https://funpay.com/orders/trade" } else { "https://funpay.com/orders/" };
        let url = if state.is_empty() { base.to_string() } else { format!("{base}?state={state}") };
        let r = if cont.is_empty() {
            self.request(false, &url, Body::None, false)?
        } else {
            self.request(true, &url, Body::Form(vec![("continue".into(), cont.into())]), true)?
        };
        if r.status >= 400 {
            return Err(format!("Список заказов не открылся (HTTP {})", r.status));
        }
        Ok(crate::money::parse_trade(&r.text))
    }

    /// Страница «Финансов» (users/transactions).
    pub fn transactions_page(&mut self, cont: &str) -> Result<(Vec<crate::money::Txn>, String), String> {
        self.ensure_auth(false)?;
        let body = Body::Form(vec![
            ("user_id".into(), self.app.user_id.clone()),
            ("filter".into(), String::new()),
            ("continue".into(), cont.into()),
        ]);
        let r = self.request(true, "https://funpay.com/users/transactions", body, true)?;
        if r.status >= 400 {
            return Err(format!("Финансы не открылись (HTTP {})", r.status));
        }
        if cont.is_empty() {
            crate::log::write(&format!("финансы, разметка строк: {}", crate::money::txn_markup_summary(&r.text)));
        }
        Ok(crate::money::parse_transactions(&r.text))
    }

    pub fn user_id(&self) -> String {
        self.app.user_id.clone()
    }

    /// POST lots/offerSave. Ok(ответ), если FunPay не сообщил об ошибке.
    fn offer_save(&mut self, form: Vec<(String, String)>, referer: &str) -> Result<serde_json::Value, String> {
        let _ = referer;
        let r = self.request(true, "https://funpay.com/lots/offerSave", Body::Form(form), true)?;
        if r.status >= 400 {
            crate::log::write(&format!("offerSave HTTP {}: {}", r.status, r.text.chars().take(300).collect::<String>()));
            return Err(format!("FunPay не сохранил лот (HTTP {})", r.status));
        }
        let v: serde_json::Value = serde_json::from_str(&r.text).unwrap_or(serde_json::Value::Null);
        let err_flag = match v.get("error") {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
            Some(serde_json::Value::String(s)) => !s.is_empty() && s != "0" && s != "false",
            _ => false,
        };
        let errors = v.get("errors").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        if !err_flag && errors.is_empty() {
            return Ok(v);
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(m) = v.get("msg").and_then(|m| m.as_str()).filter(|m| !m.is_empty()) {
            parts.push(m.to_string());
        }
        for e in errors {
            match e {
                serde_json::Value::Array(a) if a.len() >= 2 => parts.push(format!("{}: {}", a[0].as_str().unwrap_or(""), a[1].as_str().unwrap_or(""))),
                serde_json::Value::String(s) => parts.push(s),
                _ => {}
            }
        }
        crate::log::write(&format!("offerSave отказ: {}", r.text.chars().take(300).collect::<String>()));
        Err(if parts.is_empty() { "FunPay не сохранил лот".into() } else { parts.join("; ") })
    }

    /// Временный лот с кодом для подтверждения аккаунта на сервере описаний
    /// (node 2046, «Прочее для прочих игр», цена 1000, название «FPT Verify код»).
    pub fn create_verify_lot(&mut self, code: &str) -> Result<(), String> {
        self.ensure_auth(false)?;
        let node = "2046";
        let r = self.request(false, &format!("https://funpay.com/lots/offerEdit?node={node}"), Body::None, false)?;
        if r.status >= 400 {
            return Err(format!("Форма лота не открылась (HTTP {})", r.status));
        }
        let mut f = crate::lots::parse_form(&r.text).map_err(|e| {
            crate::log::write(&format!("offerEdit: {e}"));
            "FunPay не отдал форму лота".to_string()
        })?;
        if f.csrf.is_empty() {
            f.csrf = self.app.csrf.clone();
        }
        let title = format!("FPT Verify {code}");
        f.set("offer_id", "0");
        f.set("node_id", node);
        f.set("price", "1000");
        f.set("fields[summary][ru]", &title);
        if f.get("fields[summary][en]").is_some() {
            f.set("fields[summary][en]", &title);
        }
        f.set("fields[desc][ru]", code);
        f.set("active", "on");
        f.set("amount", "1");
        f.fields.retain(|x| x.name != "deleted");
        fill_required(&mut f, code, &[]);
        let referer = format!("https://funpay.com/lots/offerEdit?node={node}");
        // FunPay может назвать ещё поле, которое ему не понравилось: заполняем и пробуем снова
        let mut last = String::new();
        for _ in 0..3 {
            match self.offer_save(f.body(), &referer) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    let named: Vec<String> = e.split(';').filter_map(|p| p.split_once(':').map(|x| x.0.trim().to_string())).filter(|n| !n.is_empty()).collect();
                    last = e;
                    if named.is_empty() {
                        break;
                    }
                    fill_required(&mut f, code, &named);
                }
            }
        }
        Err(last)
    }

    /// Произвольный запрос к funpay.com для плагинов: куки подставляются здесь и наружу не отдаются.
    /// Перенаправления идут только внутри funpay.com.
    pub fn raw(&mut self, method: &str, url: &str, body: Option<(String, Vec<u8>)>, headers: &[(String, String)]) -> Result<(u16, String, String), String> {
        self.ensure_auth(false)?;
        if let Some(r) = paused(&self.gk) {
            return Err(r);
        }
        let mut url = url.to_string();
        let mut method = method.to_uppercase();
        let mut body = body;
        for _ in 0..6 {
            if !is_funpay_url(&url) {
                return Err("Перенаправление за пределы funpay.com заблокировано".into());
            }
            let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| "Неизвестный метод запроса".to_string())?;
            let mut rb = self
                .http
                .request(m, &url)
                .header("Cookie", self.cookie_header(false))
                .header("FunPay-Client", CLIENT_HEADER)
                .header("Accept-Language", "ru-RU,ru;q=0.9,en;q=0.8");
            for (k, v) in headers {
                let kl = k.to_ascii_lowercase();
                // куки, хост, User-Agent и FunPay-Client у всех запросов программы одни, плагин их не меняет
                if kl == "cookie" || kl == "host" || kl == "user-agent" || kl == "funpay-client" || kl.starts_with("sec-") {
                    continue;
                }
                rb = rb.header(k.as_str(), v.as_str());
            }
            if let Some((ct, b)) = &body {
                if !ct.is_empty() {
                    rb = rb.header("Content-Type", ct.as_str());
                }
                rb = rb.body(b.clone());
            }
            let resp = match rb.send() {
                Ok(r) => r,
                Err(e) => {
                    let e = net_err(e);
                    self.trace_line(&method, &url, None, &e);
                    return Err(e);
                }
            };
            self.capture(resp.headers());
            let status = resp.status().as_u16();
            if (300..400).contains(&status) {
                if let Some(loc) = resp.headers().get(LOCATION).and_then(|l| l.to_str().ok()) {
                    self.trace_line(&method, &url, Some(status), "перенаправление");
                    url = if loc.starts_with("http") { loc.to_string() } else { parse::abs_url(loc) };
                    method = "GET".into();
                    body = None;
                    continue;
                }
            }
            let text = resp.text().map_err(net_err)?;
            self.trace_line(&method, &url, Some(status), &text);
            return Ok((status, text, url));
        }
        Err("Слишком много перенаправлений".into())
    }

    pub fn csrf(&mut self) -> String {
        let _ = self.ensure_auth(false);
        self.app.csrf.clone()
    }

    pub fn username(&self) -> String {
        self.app.username.clone()
    }

    /// Поднять свои лоты. Логика как в FunPay Cardinal и мобильном приложении:
    /// для каждой игры один запрос lots/raise с game_id, node_id и всеми node_ids[].
    /// skip: игры, у которых срок поднятия ещё не наступил, их не трогаем.
    pub fn raise_lots(&mut self, skip: &[String]) -> Result<Vec<RaiseResult>, String> {
        self.ensure_auth(false)?;
        let groups = self.my_raise_groups()?;
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        // игра раздела: из каталога GET /api/catalog/get (у каждого варианта игры свой game_id)
        let mut games: Vec<(String, String, Vec<String>)> = Vec::new();
        let mut map = catalog_map(self, false);
        if groups.iter().any(|g| !map.contains_key(&g.node)) {
            map = catalog_map(self, true);
        }
        for g in groups {
            let game = map.get(&g.node).cloned().unwrap_or_else(|| g.game.clone());
            if game.is_empty() {
                continue;
            }
            match games.iter_mut().find(|x| x.0 == game) {
                Some(x) => {
                    if !x.2.contains(&g.node) {
                        x.2.push(g.node.clone());
                    }
                }
                None => games.push((game, g.title.clone(), vec![g.node.clone()])),
            }
        }
        let mut out = Vec::new();
        for (game, title, nodes) in games {
            if skip.iter().any(|g| g == &game) {
                continue;
            }
            let mut form = vec![("game_id".to_string(), game.clone()), ("node_id".to_string(), nodes[0].clone())];
            for n in &nodes {
                form.push(("node_ids[]".to_string(), n.clone()));
            }
            let mut res = self.request(true, "https://funpay.com/lots/raise", Body::Form(form), true)?;
            let mut v: serde_json::Value = serde_json::from_str(&res.text).unwrap_or_default();
            // FunPay просит выбрать разделы: берём их из окна и повторяем
            if v.get("modal").is_some() || (v.get("url").and_then(|u| u.as_str()).map(|u| !u.is_empty()).unwrap_or(false) && !json_err(&v)) {
                let init = self.request(true, "https://funpay.com/lots/raise", Body::Form(vec![("game_id".into(), game.clone()), ("node_id".into(), nodes[0].clone())]), true)?;
                let iv: serde_json::Value = serde_json::from_str(&init.text).unwrap_or_default();
                let modal = iv.get("modal").and_then(|m| m.as_str()).unwrap_or("");
                // Только галочки разделов. Раньше брались все value="число" из окна, и в node_id
                // попадало чужое число, на что FunPay отвечал "Категория не найдена".
                let ids: Vec<String> = RE_INPUT_TAG
                    .find_iter(modal)
                    .map(|m| m.as_str())
                    .filter(|t| t.contains(r#"type="checkbox""#))
                    .filter_map(|t| RE_VALUE_ID.captures(t).map(|c| c[1].to_string()))
                    .collect();
                // игра и раздел из окна (data-game / data-node), как у кнопки FunPay
                let box_tag = RE_RAISE_BOX.find(modal).map(|m| m.as_str()).unwrap_or("");
                let m_game = RE_DATA_GAME.captures(box_tag).map(|c| c[1].to_string()).unwrap_or_else(|| game.clone());
                let m_node = RE_DATA_NODE.captures(box_tag).map(|c| c[1].to_string()).unwrap_or_else(|| nodes[0].clone());
                if !ids.is_empty() {
                    let mut form = vec![("game_id".to_string(), m_game), ("node_id".to_string(), m_node)];
                    for n in &ids {
                        form.push(("node_ids[]".to_string(), n.clone()));
                    }
                    std::thread::sleep(Duration::from_millis(800));
                    res = self.request(true, "https://funpay.com/lots/raise", Body::Form(form), true)?;
                    v = serde_json::from_str(&res.text).unwrap_or_default();
                } else {
                    v = iv;
                }
            }
            let msg = v.get("msg").and_then(|m| m.as_str()).unwrap_or("").to_string();
            let wait_field = v.get("wait").and_then(|w| w.as_i64()).unwrap_or(0);
            let (status, wait) = if is_wait_message(&msg) {
                ("wait".to_string(), if wait_field > 0 { wait_field } else { parse_wait_seconds(&msg) })
            } else if !json_err(&v) && res.status < 400 {
                ("raised".to_string(), if wait_field > 0 { wait_field } else { 3600 })
            } else {
                ("error".to_string(), 0)
            };
            out.push(RaiseResult { game, title, nodes, status, wait, msg });
            std::thread::sleep(Duration::from_millis(1000));
        }
        Ok(out)
    }

    /// Разделы своих лотов с профиля. Список меняется редко: обновляем раз в 45 минут.
    fn my_raise_groups(&mut self) -> Result<Vec<parse::RaiseGroup>, String> {
        if let Some((t, g)) = &self.raise_groups {
            if t.elapsed() < Duration::from_secs(45 * 60) {
                return Ok(g.clone());
            }
        }
        let uid = self.app.user_id.clone();
        let r = self.request(false, &format!("https://funpay.com/users/{uid}/"), Body::None, false)?;
        if r.status >= 400 {
            return Err(format!("Профиль не открылся (HTTP {})", r.status));
        }
        let g = parse::parse_raise_groups(&r.text);
        self.raise_groups = Some((Instant::now(), g.clone()));
        Ok(g)
    }

    /// Лента событий работает: runner её отдаёт и последнее чтение прошло без ошибок.
    pub fn events_active(&self) -> bool {
        self.events_on && !self.ev_dead && self.ev_fails == 0 && events_cursor(&self.app.user_id).is_some()
    }

    /// Чтение ленты событий (GET /api/events/get), если runner сообщил о новых. Курсор хранится
    /// на диске для каждого аккаунта и сохраняется после обработки страницы; тег events из того
    /// ответа runner уходит дальше только после всех страниц. При ошибке пауза растёт, повтор
    /// с последнего сохранённого курсора. handle получает события заказов одной страницы.
    pub fn read_events(&mut self, handle: &mut dyn FnMut(&mut Fp, Vec<serde_json::Value>) -> Result<(), String>) {
        let Some(pending) = self.ev_pending.clone() else { return };
        if self.ev_dead || self.ev_retry_at.map(|t| Instant::now() < t).unwrap_or(false) {
            return;
        }
        let uid = self.app.user_id.clone();
        match self.read_events_inner(&uid, handle) {
            Ok(()) => {
                self.ev_tag = pending;
                self.ev_pending = None;
                self.ev_fails = 0;
                self.ev_retry_at = None;
            }
            Err(e) => {
                self.ev_fails += 1;
                self.ev_retry_at = Some(Instant::now() + backoff(self.ev_fails));
                crate::log::write(&format!("лента событий: {e}"));
            }
        }
    }

    fn events_page(&mut self, after: Option<&str>) -> Result<serde_json::Value, String> {
        let url = match after {
            Some(a) => format!("https://funpay.com/api/events/get?after={}", url_enc(a)),
            None => "https://funpay.com/api/events/get".to_string(),
        };
        let r = self.request(false, &url, Body::None, true)?;
        if r.status != 200 {
            return Err(format!("HTTP {}", r.status));
        }
        let v: serde_json::Value = serde_json::from_str(&r.text).map_err(|_| "ответ не JSON".to_string())?;
        if v.get("status").and_then(|s| s.as_str()) != Some("SUCCESS") {
            return Err("неуспешный ответ".into());
        }
        v.get("data").filter(|d| d.get("next_cursor").and_then(|c| c.as_str()).is_some()).cloned().ok_or_else(|| "нет данных".to_string())
    }

    fn read_events_inner(&mut self, uid: &str, handle: &mut dyn FnMut(&mut Fp, Vec<serde_json::Value>) -> Result<(), String>) -> Result<(), String> {
        const KNOWN: [&str; 5] = ["order.paid", "order.closed", "order.refunded", "order.partially_refunded", "order.reopened"];
        let mut cursor = match events_cursor(uid) {
            Some(c) => c,
            None => {
                // первый запуск: лента включается и отдаёт курсор на текущем конце
                let c = self.events_page(None)?.get("next_cursor").and_then(|c| c.as_str()).unwrap_or("").to_string();
                set_events_cursor(uid, &c);
                c
            }
        };
        for _ in 0..50 {
            let d = self.events_page(Some(&cursor))?;
            let next = d.get("next_cursor").and_then(|c| c.as_str()).unwrap_or("").to_string();
            if d.get("cursor_expired").and_then(|c| c.as_bool()).unwrap_or(false) {
                cursor = next;
                set_events_cursor(uid, &cursor);
                continue;
            }
            let events: Vec<serde_json::Value> = d
                .get("events")
                .and_then(|e| e.as_array())
                .map(|a| {
                    a.iter()
                        .filter(|e| KNOWN.contains(&e.get("type").and_then(|t| t.as_str()).unwrap_or("")) && e.pointer("/order/order_uid").and_then(|u| u.as_str()).is_some())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if !events.is_empty() {
                handle(self, events)?;
            }
            cursor = next;
            set_events_cursor(uid, &cursor);
            if !d.get("has_more").and_then(|h| h.as_bool()).unwrap_or(false) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1500 + rand::random::<u64>() % 500));
        }
        Ok(())
    }

    /// Заказы по номерам через POST /api/orders/get (до 10 за запрос).
    pub fn orders_api(&mut self, uids: &[String]) -> Result<serde_json::Map<String, serde_json::Value>, String> {
        let mut out = serde_json::Map::new();
        for chunk in uids.chunks(10) {
            let body = serde_json::json!({ "order_uids": chunk, "include": ["users"] }).to_string();
            let r = self.request(true, "https://funpay.com/api/orders/get", Body::Json(body), true)?;
            if r.status != 200 {
                return Err(format!("заказы: HTTP {}", r.status));
            }
            let v: serde_json::Value = serde_json::from_str(&r.text).map_err(|_| "заказы: ответ не JSON".to_string())?;
            if let Some(m) = v.get("data").and_then(|d| d.as_object()) {
                out.extend(m.clone());
            }
        }
        Ok(out)
    }

    /// Числовой id чата по имени (users-1-2) из списка чатов, если он известен.
    pub fn chat_id_by_name(&self, name: &str) -> Option<String> {
        self.node_names.iter().find(|(_, n)| n.as_str() == name).map(|(id, _)| id.clone())
    }

    /// Ищет свой лот по тексту в названии и возвращает его id.
    pub fn find_my_offer(&mut self, needle: &str) -> Option<String> {
        let uid = self.app.user_id.clone();
        let p = self.profile(&uid).ok()?;
        for g in &p.groups {
            for o in &g.offers {
                if o.title.contains(needle) {
                    if let Some(id) = o.url.split("id=").nth(1).map(|s| s.split('&').next().unwrap_or("").to_string()).filter(|s| !s.is_empty()) {
                        return Some(id);
                    }
                }
            }
        }
        None
    }

    /// Удаляет свой лот.
    pub fn delete_offer(&mut self, offer_id: &str) -> Result<(), String> {
        self.ensure_auth(false)?;
        let r = self.request(false, &format!("https://funpay.com/lots/offerEdit?offer={offer_id}"), Body::None, false)?;
        let form = parse::parse_offer_form(&r.text);
        let csrf = form.iter().find(|(k, _)| k == "csrf_token").map(|x| x.1.clone()).unwrap_or_else(|| self.app.csrf.clone());
        let body = vec![("csrf_token".to_string(), csrf), ("offer_id".to_string(), offer_id.to_string()), ("deleted".to_string(), "1".to_string())];
        self.offer_save(body, &format!("https://funpay.com/lots/offerEdit?offer={offer_id}")).map(|_| ())
    }

    // ------------------------------------------------------------ мои лоты

    /// Продажи новее cutoff, страницу за страницей (не больше max_pages). progress получает число загруженных.
    pub fn sales_since(&mut self, cutoff: Option<chrono::NaiveDateTime>, max_pages: usize, progress: &mut dyn FnMut(usize)) -> Result<Vec<crate::money::TradeItem>, String> {
        let now = now_msk();
        let mut all = Vec::new();
        let mut cont = String::new();
        for _ in 0..max_pages {
            let (items, next) = self.trade_page(true, "", &cont)?;
            let older = cutoff.is_some_and(|c| items.iter().filter_map(|t| parse::parse_fp_date(&t.date, now)).any(|d| d < c));
            all.extend(items);
            progress(all.len());
            if older || next.is_empty() {
                break;
            }
            cont = next;
        }
        Ok(all)
    }

    /// Подробности операции из "Финансов", как в окне на сайте: (название, строки, ссылка на внешнюю транзакцию).
    pub fn transaction_info(&mut self, id: &str) -> Result<(String, Vec<(String, String)>, String), String> {
        self.ensure_auth(false)?;
        let r = self.request(false, &format!("https://funpay.com/users/transaction?id={id}"), Body::None, true)?;
        if r.status >= 400 {
            return Err(format!("FunPay не открыл операцию (HTTP {})", r.status));
        }
        let v: serde_json::Value = serde_json::from_str(&r.text).map_err(|_| "FunPay ответил не так, как ждали".to_string())?;
        let html = v.get("html").and_then(|h| h.as_str()).ok_or("В ответе нет данных об операции")?;
        Ok(parse::parse_transaction_info(html))
    }

    /// Сводка для виджетов: баланс и продажи за сегодня со страницы продаж, по желанию лоты.
    pub fn stats(&mut self, lots: bool) -> Result<crate::feat5::Stats, String> {
        use crate::money::{parse_amount, TradeState};
        self.ensure_auth(false)?;
        let r = self.request(false, "https://funpay.com/orders/trade", Body::None, false)?;
        if r.status >= 400 {
            return Err(format!("Продажи не открылись (HTTP {})", r.status));
        }
        let mut s = crate::feat5::Stats { balance: parse::parse_main(&r.text).map(|d| d.balance).unwrap_or_default(), ..Default::default() };
        let (list, _) = crate::money::parse_trade(&r.text);
        let now = now_msk();
        let mut sums: Vec<(String, f64)> = Vec::new();
        for t in &list {
            if t.state == TradeState::Paid {
                s.paid += 1;
            }
            let today = parse::parse_fp_date(&t.date, now).map(|d| d.date() == now.date()).unwrap_or(false);
            if today && t.state != TradeState::Refunded {
                s.sales += 1;
                let (v, cur) = parse_amount(&t.price);
                match sums.iter_mut().find(|x| x.0 == cur) {
                    Some(x) => x.1 += v,
                    None => sums.push((cur, v)),
                }
            }
        }
        s.sales_sum = sums
            .iter()
            .map(|(c, v)| crate::money::fmt_amount(*v, c).trim_start_matches('+').to_string())
            .collect::<Vec<_>>()
            .join(", ");
        if lots {
            if let Ok(l) = self.my_lots() {
                s.lots = Some((l.iter().filter(|x| x.active).count(), l.len()));
            }
        }
        Ok(s)
    }

    pub fn my_lots(&mut self) -> Result<Vec<crate::lots::MyLot>, String> {
        self.ensure_auth(false)?;
        let uid = self.app.user_id.clone();
        let r = self.request(false, &format!("https://funpay.com/users/{uid}/"), Body::None, false)?;
        if r.status >= 400 {
            return Err(format!("Профиль не открылся (HTTP {})", r.status));
        }
        Ok(crate::lots::parse_my_lots(&r.text))
    }

    /// Форма лота: offer=ID для своего лота, node=ID для нового в категории.
    pub fn lot_form(&mut self, query: &str) -> Result<crate::lots::Form, String> {
        self.ensure_auth(false)?;
        let r = self.request(false, &format!("https://funpay.com/lots/offerEdit?{query}"), Body::None, false)?;
        if r.status == 401 || r.status == 403 {
            return Err("FunPay не пустил: войдите в аккаунт заново".into());
        }
        if r.status >= 400 {
            return Err(format!("Форма лота не открылась (HTTP {})", r.status));
        }
        let mut f = crate::lots::parse_form(&r.text)?;
        if f.csrf.is_empty() {
            f.csrf = self.app.csrf.clone();
        }
        Ok(f)
    }

    pub fn lot_save(&mut self, form: &crate::lots::Form, referer: &str) -> Result<(), String> {
        self.offer_save(form.body(), referer).map(|_| ())
    }

    /// Включить или выключить лот.
    pub fn lot_set_active(&mut self, id: &str, node: &str, on: bool) -> Result<(), String> {
        let mut f = self.lot_form(&format!("offer={id}"))?;
        f.set("active", if on { "on" } else { "" });
        if on && f.db_amount == Some(0) && f.get("amount").map(|a| a.value.trim().is_empty() || a.value.trim() == "0").unwrap_or(false) {
            f.set("amount", "1");
        }
        if f.value("node_id").is_empty() && !node.is_empty() {
            f.set("node_id", node);
        }
        self.lot_save(&f, &format!("https://funpay.com/lots/offerEdit?offer={id}"))
    }

    /// Копия лота в той же категории: пустая форма категории, значения из оригинала.
    pub fn lot_copy(&mut self, id: &str, node: &str) -> Result<(), String> {
        let src = self.lot_form(&format!("offer={id}"))?;
        let node = if src.value("node_id").is_empty() { node.to_string() } else { src.value("node_id") };
        if node.is_empty() {
            return Err("Не понял, в какой категории лот".into());
        }
        let mut blank = self.lot_form(&format!("node={node}"))?;
        let names: Vec<String> = blank.fields.iter().map(|f| f.name.clone()).collect();
        for n in names {
            match n.as_str() {
                "offer_id" => blank.set(&n, "0"),
                "node_id" => blank.set(&n, &node),
                "deleted" => {}
                _ => {
                    if let Some(v) = src.get(&n) {
                        let v = v.value.clone();
                        blank.set(&n, &v);
                    }
                }
            }
        }
        blank.fields.retain(|f| f.name != "deleted");
        self.lot_save(&blank, &format!("https://funpay.com/lots/offerEdit?node={node}"))
    }

    /// Аватарка со страницы профиля (на главной её иногда нет).
    pub fn profile_avatar(&mut self, user_id: &str) -> Option<String> {
        let r = self.request(false, &format!("https://funpay.com/users/{user_id}/"), Body::None, false).ok()?;
        parse::parse_profile_avatar(&r.text)
    }
}

fn net_err(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "FunPay долго не отвечает".into()
    } else if e.is_connect() {
        "Нет связи с FunPay".into()
    } else {
        format!("Ошибка сети: {e}")
    }
}

pub fn is_cloudflare(html: &str) -> bool {
    html.contains("cf-browser-verification") || html.contains("challenge-platform") && !html.contains("data-app-data")
}

/// Причина отказа в отправке из ответа runner, None если всё ушло.
/// Курсоры ленты событий по аккаунтам: файл events_cursor.json в папке программы.
fn events_cursor_file() -> std::path::PathBuf {
    crate::config::dir().join("events_cursor.json")
}

fn events_cursor(uid: &str) -> Option<String> {
    let t = std::fs::read_to_string(events_cursor_file()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&t).ok()?;
    v.get(uid).and_then(|c| c.as_str()).filter(|c| !c.is_empty()).map(|c| c.to_string())
}

fn set_events_cursor(uid: &str, cursor: &str) {
    let mut v: serde_json::Value = std::fs::read_to_string(events_cursor_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| serde_json::json!({}));
    if let Some(o) = v.as_object_mut() {
        o.insert(uid.to_string(), serde_json::Value::String(cursor.to_string()));
    }
    let _ = std::fs::write(events_cursor_file(), v.to_string());
}

fn url_enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// Каталог: раздел лотов -> игра. Хранится в файле, обновляется раз в сутки,
/// а если нужного раздела в нём нет, сразу, но не чаще раза в час.
static CATALOG: std::sync::Mutex<Option<(i64, std::collections::HashMap<String, String>)>> = std::sync::Mutex::new(None);

fn catalog_file() -> std::path::PathBuf {
    crate::config::dir().join("catalog_lots.json")
}

fn catalog_map(fp: &mut Fp, missing: bool) -> std::collections::HashMap<String, String> {
    let now = chrono::Utc::now().timestamp();
    let mut g = CATALOG.lock().unwrap();
    if g.is_none() {
        if let Ok(t) = std::fs::read_to_string(catalog_file()) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                let at = v.get("at").and_then(|a| a.as_i64()).unwrap_or(0);
                let map = v.get("map").and_then(|m| m.as_object()).map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect()).unwrap_or_default();
                *g = Some((at, map));
            }
        }
    }
    let age = g.as_ref().map(|x| now - x.0).unwrap_or(i64::MAX);
    let due = age > 24 * 3600 || (missing && age > 3600);
    if due {
        drop(g);
        let fresh = load_catalog(fp);
        g = CATALOG.lock().unwrap();
        match fresh {
            Ok(map) => {
                let v = serde_json::json!({ "at": now, "map": map });
                let _ = std::fs::write(catalog_file(), v.to_string());
                *g = Some((now, map));
            }
            Err(e) => {
                crate::log::write(&format!("каталог FunPay не загрузился: {e}"));
                // не повторяем на каждом проходе: следующая попытка через час
                let old = g.take().map(|x| x.1).unwrap_or_default();
                *g = Some((now - 23 * 3600, old));
            }
        }
    }
    g.as_ref().map(|x| x.1.clone()).unwrap_or_default()
}

fn load_catalog(fp: &mut Fp) -> Result<std::collections::HashMap<String, String>, String> {
    let r = fp.request(false, "https://funpay.com/api/catalog/get", Body::None, true)?;
    if r.status >= 400 {
        return Err(format!("HTTP {}", r.status));
    }
    let v: serde_json::Value = serde_json::from_str(&r.text).map_err(|_| "ответ не JSON".to_string())?;
    let games = v.pointer("/data/games").and_then(|g| g.as_array()).ok_or("нет списка игр")?;
    let mut map = std::collections::HashMap::new();
    let id = |x: Option<&serde_json::Value>| x.map(|i| i.as_str().map(|s| s.to_string()).unwrap_or_else(|| i.to_string())).unwrap_or_default();
    for g in games {
        let gid = id(g.get("game_id"));
        for sec in g.get("sections").and_then(|s| s.as_array()).into_iter().flatten() {
            if sec.get("type_id").and_then(|t| t.as_str()) == Some("lot") {
                map.insert(id(sec.get("local_id")), gid.clone());
            }
        }
    }
    if map.is_empty() {
        return Err("каталог пустой".into());
    }
    Ok(map)
}

pub fn runner_send_error(v: &serde_json::Value) -> Option<String> {
    let resp = v.get("response");
    if let Some(serde_json::Value::Object(o)) = resp {
        if let Some(e) = o.get("error") {
            let s = match e {
                serde_json::Value::String(s) => s.trim().to_string(),
                serde_json::Value::Bool(true) => "FunPay не принял сообщение".into(),
                serde_json::Value::Number(n) if n.as_i64() != Some(0) => "FunPay не принял сообщение".into(),
                _ => String::new(),
            };
            if !s.is_empty() && s != "null" && s != "false" && s != "0" {
                return Some(if s == "true" || s == "1" { "FunPay не принял сообщение".into() } else { s });
            }
        }
        // вместо сообщения FunPay прислал ссылку (вход, проверка): сообщение не ушло
        if o.get("url").and_then(|u| u.as_str()).map(|u| !u.trim().is_empty()).unwrap_or(false) {
            return Some("FunPay не принял сообщение".into());
        }
        return None;
    }
    if error_flag(v) {
        return Some(v.get("msg").and_then(|m| m.as_str()).unwrap_or("FunPay не принял сообщение").to_string());
    }
    if matches!(resp, Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false))) {
        return Some("FunPay не принял сообщение".into());
    }
    None
}

/// Время FunPay — московское (UTC+3).
pub fn now_msk() -> chrono::NaiveDateTime {
    (chrono::Utc::now() + chrono::Duration::hours(3)).naive_utc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_url_guard() {
        assert!(is_funpay_url("https://funpay.com/lots/raise"));
        assert!(is_funpay_url("https://sfunpay.funpay.com/x"));
        assert!(!is_funpay_url("https://funpay.com.evil.ru/"));
        assert!(!is_funpay_url("https://evil.ru/?funpay.com"));
        assert!(!is_funpay_url("https://evil.ru@funpay.com.x/"));
        assert_eq!(parse_wait_seconds("Подождите 15 минут."), 840);
        assert_eq!(parse_wait_seconds("Please wait 32 seconds"), 32);
        assert_eq!(parse_wait_seconds("Подождите 2 часа."), 5400);
    }

    #[test]
    fn verify_form_filled() {
        let html = r#"<form class="form-offer-editor"><input type="hidden" name="csrf_token" value="t">
<div class="form-group"><label>Сервер</label><select name="server_id"><option value="">Выберите</option><option value="5">EU</option></select></div>
<div class="form-group"><label>Ник</label><input type="text" name="fields[nick]" value=""></div>
<div class="form-group"><label>Цена</label><input type="text" name="price" value=""></div></form>"#;
        let mut f = crate::lots::parse_form(html).unwrap();
        fill_required(&mut f, "123", &[]);
        assert_eq!(f.value("server_id"), "5");
        assert_eq!(f.value("fields[nick]"), "1");
    }

    #[test]
    fn key_cleanup() {
        let k = "abcdefghijklmnopqrstuvwxyz012345";
        assert_eq!(clean_key(k), k);
        assert_eq!(clean_key(&format!("  \"{k}\"; ")), k);
        assert_eq!(clean_key(&format!("golden_key={k}")), k);
        assert_eq!(clean_key(&format!("PHPSESSID=zz; golden_key={k}; cookie_prefs=1")), k);
        assert_eq!(clean_key(&format!("\"golden_key\": \"{k}\"")), k);
    }

    #[test]
    fn send_errors() {
        let ok: serde_json::Value = serde_json::from_str(r#"{"objects":[],"response":{"error":null}}"#).unwrap();
        assert_eq!(runner_send_error(&ok), None);
        let e: serde_json::Value = serde_json::from_str(r#"{"response":{"error":"Вы пока что не можете писать в этот чат."}}"#).unwrap();
        assert_eq!(runner_send_error(&e).unwrap(), "Вы пока что не можете писать в этот чат.");
        let f: serde_json::Value = serde_json::from_str(r#"{"response":false}"#).unwrap();
        assert!(runner_send_error(&f).is_some());
    }

    #[test]
    fn send_errors_review() {
        let u: serde_json::Value = serde_json::from_str(r#"{"response":{"url":"https://funpay.com/account/login"}}"#).unwrap();
        assert!(runner_send_error(&u).is_some());
        let n: serde_json::Value = serde_json::from_str(r#"{"error":1,"msg":"csrf"}"#).unwrap();
        assert!(runner_send_error(&n).is_some());
        assert!(error_flag(&n));
        assert!(!error_flag(&serde_json::json!({"error": 0})));
        assert!(is_maybe_sent(MAYBE_SENT));
    }

    #[test]
    fn balance_format() {
        assert_eq!(fmt_balance("105.20", "USD"), "105,2 $");
        assert_eq!(fmt_balance("1234567.05", "RUB"), "1 234 567,05 ₽");
        assert_eq!(fmt_balance("0.00", "EUR"), "0 €");
    }

    #[test]
    fn backoff_grows() {
        assert!(backoff(1) >= Duration::from_secs(5) && backoff(1) <= Duration::from_secs(6));
        assert!(backoff(3) >= Duration::from_secs(20));
        assert!(backoff(30) <= Duration::from_secs(360));
    }

    #[test]
    fn pause_blocks_requests() {
        let gk = "testpausekey000000000000000000000";
        set_pause(gk, 60, "Аккаунт заблокирован: тест");
        let mut fp = Fp::new(gk, BTreeMap::new());
        let e = fp.ensure_auth(false).unwrap_err();
        assert!(e.contains("заблокирован"));
        assert!(fp.raw("GET", "https://funpay.com/", None, &[]).is_err());
        clear_pause(gk);
        assert!(paused(gk).is_none());
    }

    #[test]
    fn chat_panel_parse() {
        let (n, u) = parse::parse_chat_panel(r#"<div class="param-item"><h5>Покупатель смотрит</h5><div><a href="https://funpay.com/lots/offer?id=123">Аккаунт с ранговым доступом</a></div></div>"#);
        assert_eq!(n, "Аккаунт с ранговым доступом");
        assert!(u.ends_with("id=123"));
        assert_eq!(parse::parse_chat_panel("<div></div>"), (String::new(), String::new()));
    }

    #[test]
    fn cookie_has_client_tag() {
        let mut c = BTreeMap::new();
        c.insert("PHPSESSID".to_string(), "abc".to_string());
        let fp = Fp::new("KEY", c);
        let h = fp.cookie_header(false);
        assert!(h.starts_with("golden_key=KEY"));
        assert!(h.contains("PHPSESSID=abc"));
        assert!(!h.contains("fpt_client"));
        assert!(CLIENT_HEADER.starts_with("FunPayToolsDesktop/"));
        assert!(!fp.cookie_header(true).contains("PHPSESSID"));
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Живой запрос к FunPay без входа: история общего чата. cargo test live_ -- --ignored
    #[test]
    #[ignore]
    fn live_flood_history() {
        let mut fp = Fp::new("guest", Default::default());
        let mut ctx = AuthorCtx::default();
        let (msgs, more, name) = fp.history("flood", None, &mut ctx).expect("history");
        assert_eq!(name, "flood");
        assert!(msgs.len() > 20, "{}", msgs.len());
        assert!(more);
        let first = msgs[0].id;
        let (older, _, _) = fp.history("flood", Some(first), &mut ctx).expect("older");
        assert!(older.iter().all(|m| m.id < first));
        println!("ok: {} msgs, {} older, last: {} {:?}", msgs.len(), older.len(), msgs.last().unwrap().author, msgs.last().unwrap().ts);
    }

    #[test]
    #[ignore]
    fn live_gchat_fetch() {
        let g = crate::gchat::GChat::new();
        let list = g.fetch(0).expect("fetch");
        println!("gchat: {} msgs; cfg active={}", list.len(), g.config().active);
        if let Some(m) = list.last() {
            println!("{} {} {}", m.nick, m.ts, m.text.chars().take(40).collect::<String>());
        }
    }
}
