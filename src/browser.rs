//! Встроенный браузер: WebView2 внутри окна приложения (дочернее окно поверх области чата),
//! с куками аккаунта. Используется для входа и для ссылок FunPay.
//! На других системах ссылки открываются во внешнем браузере.

#[cfg(windows)]
mod imp {
    use crate::ui::post;
    use crate::AppWindow;
    use slint::ComponentHandle;
    use std::cell::RefCell;
    use wry::dpi::{LogicalPosition, LogicalSize};
    use wry::{NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

    struct View {
        id: i32,
        wv: WebView,
    }

    /// Один профиль WebView2 (общие куки) и по вкладке на страницу.
    struct Browser {
        ctx: WebContext,
        views: Vec<View>,
        active: i32,
        rect: (f32, f32, f32, f32),
        visible: bool,
    }

    thread_local! {
        static B: RefCell<Option<Browser>> = const { RefCell::new(None) };
    }

    static LOADER: &[u8] = include_bytes!("../patches/webview2-com-sys-0.39.1/x64/WebView2Loader.dll");

    /// Кладём WebView2Loader.dll в папку приложения и загружаем по полному пути.
    fn ensure_loader() -> bool {
        #[link(name = "kernel32")]
        extern "system" {
            fn LoadLibraryW(name: *const u16) -> isize;
        }
        let p = crate::config::dir().join("WebView2Loader.dll");
        let need = std::fs::metadata(&p).map(|m| m.len() != LOADER.len() as u64).unwrap_or(true);
        if need {
            let _ = std::fs::write(&p, LOADER);
        }
        let w: Vec<u16> = p.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { LoadLibraryW(w.as_ptr()) != 0 }
    }

    const NO_WV2: &str = "Не получилось открыть браузер: на компьютере нет Microsoft Edge WebView2. Установите его с сайта Microsoft или войдите другим способом.";

    static LOGIN_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn new_view(app: &AppWindow, ctx: &mut WebContext, id: i32) -> Result<WebView, String> {
        use slint::winit_030::WinitWindowAccessor;
        use wry::WebViewBuilderExtWindows;
        app.window()
            .with_winit_window(|w| {
                let mut b = WebViewBuilder::new_with_web_context(ctx);
                if id == 0 {
                    // Окно входа живёт в отдельном приватном профиле: у него свои куки, без сессии
                    // текущего аккаунта, и они пропадают, когда окно закрывается. Поэтому при
                    // добавлении аккаунта FunPay не пускает в уже вошедший, и ничего не нужно
                    // стирать или разлогинивать (выход на сайте убил бы и сессию в приложении).
                    // Два имени по очереди: прошлое приватное окно точно уже закрыто.
                    let n = LOGIN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 2;
                    b = b.with_incognito(true).with_profile_name(format!("fptlogin{n}"));
                } else {
                    // вкладки с куками аккаунта представляются сайту так же, как запросы программы
                    b = b.with_user_agent(crate::fp::ua());
                }
                b.with_url("about:blank")
                    .with_visible(false)
                    .with_bounds(Rect { position: LogicalPosition::new(0, 0).into(), size: LogicalSize::new(10, 10).into() })
                    .with_document_title_changed_handler(move |t| post(move |u| u.tab_title(id, t)))
                    .with_on_page_load_handler(move |ev, url| {
                        let loading = matches!(ev, PageLoadEvent::Started);
                        post(move |u| u.tab_state(id, url, loading));
                    })
                    .with_new_window_req_handler(move |url, _| {
                        // ссылки «в новом окне» открываем новой вкладкой
                        post(move |u| u.open_url(url));
                        NewWindowResponse::Deny
                    })
                    .build_as_child(w)
                    .map_err(|e| e.to_string())
            })
            .ok_or_else(|| "Окно ещё не готово".to_string())?
    }

    // Крейт cookie отрезает у домена ведущую точку (Cookie::domain() для ".funpay.com" отдаёт
    // "funpay.com"), а wry берёт домен именно оттуда. Поэтому wry не мог ни создать, ни удалить
    // куку на весь домен ".funpay.com": удалялась и ставилась только кука для "funpay.com".
    // Кука golden_key, которую FunPay выдал при входе в другой аккаунт, оставалась рядом с нашей,
    // и сайт открывался под тем аккаунтом. Две точки "..funpay.com" после обрезки дают ".funpay.com",
    // так удаляем и такие куки. Свои куки кладём только для funpay.com, как и раньше: на весь
    // домен их нельзя, тогда PHPSESSID сайта уходит и на support.funpay.com, и вход в
    // поддержку зацикливается (ERR_TOO_MANY_REDIRECTS, потом 429).
    const MAIN_HOST: &str = "funpay.com";

    fn is_funpay(c: &wry::cookie::Cookie<'_>) -> bool {
        c.domain().map(|d| d.trim_start_matches('.').ends_with("funpay.com")).unwrap_or(false)
    }

    /// Удаляет куку в обоих вариантах: для самого домена и для домена с поддоменами.
    fn delete_both(wv: &WebView, c: &wry::cookie::Cookie<'_>) {
        let host = c.domain().unwrap_or("funpay.com").trim_start_matches('.').to_string();
        let path = c.path().unwrap_or("/").to_string();
        for d in [host.clone(), format!("..{host}")] {
            let del = wry::cookie::Cookie::build((c.name().to_string(), c.value().to_string()))
                .domain(d)
                .path(path.clone())
                .build();
            let _ = wv.delete_cookie(&del);
        }
    }

    fn set_cookies(wv: &WebView, cookies: &[(String, String)]) {
        if cookies.is_empty() {
            return;
        }
        // Перед тем как положить куки аккаунта, убираем такие же старые. Если в браузере был
        // другой аккаунт (другой golden_key), убираем все куки FunPay, чтобы от него ничего не осталось.
        let new_gk = cookies.iter().find(|(k, _)| k == "golden_key").map(|(_, v)| v.as_str());
        if let Ok(list) = wv.cookies() {
            let cur: Vec<_> = list.into_iter().filter(|c| is_funpay(c)).collect();
            let switching = cur.iter().any(|c| c.name() == "golden_key" && Some(c.value()) != new_gk);
            for c in &cur {
                // одноимённые куки поддоменов (PHPSESSID на support.funpay.com) не трогаем,
                // кроме смены аккаунта
                let main = c.domain().map(|d| d.trim_start_matches('.') == MAIN_HOST).unwrap_or(false);
                if switching || (main && cookies.iter().any(|(k, _)| k == c.name())) {
                    delete_both(wv, c);
                }
            }
        }
        for (k, v) in cookies {
            let c = wry::cookie::Cookie::build((k.clone(), v.clone()))
                .domain(MAIN_HOST)
                .path("/")
                .secure(true)
                .http_only(k == "golden_key" || k == "PHPSESSID")
                .build();
            let _ = wv.set_cookie(&c);
        }
    }

    /// Открывает (или переиспользует) вкладку id и грузит в неё адрес. Вкладка 0 — вход.
    pub fn open_tab(app: &AppWindow, id: i32, url: &str, cookies: &[(String, String)]) -> Result<(), String> {
        let exists = B.with(|b| b.borrow().is_some());
        if !exists {
            if !ensure_loader() {
                return Err(NO_WV2.into());
            }
            let ctx = WebContext::new(Some(crate::config::dir().join("WebView2")));
            B.with(|b| *b.borrow_mut() = Some(Browser { ctx, views: Vec::new(), active: -1, rect: (0.0, 0.0, 0.0, 0.0), visible: false }));
        }
        let has = B.with(|b| b.borrow().as_ref().map(|br| br.views.iter().any(|v| v.id == id)).unwrap_or(false));
        if !has {
            let res = B.with(|b| {
                let mut g = b.borrow_mut();
                let br = g.as_mut().unwrap();
                new_view(app, &mut br.ctx, id)
            });
            let wv = res.map_err(|e| {
                crate::log::write(&format!("webview2: {e}"));
                NO_WV2.to_string()
            })?;
            B.with(|b| b.borrow_mut().as_mut().unwrap().views.push(View { id, wv }));
        }
        B.with(|b| {
            let mut g = b.borrow_mut();
            let br = g.as_mut().unwrap();
            if let Some(v) = br.views.iter().find(|v| v.id == id) {
                set_cookies(&v.wv, cookies);
                let _ = v.wv.load_url(url);
            }
        });
        show_tab(id);
        Ok(())
    }

    /// Вход через браузер: вкладка 0, каждый раз новая (новый приватный профиль).
    pub fn open(app: &AppWindow, url: &str, cookies: &[(String, String)]) -> Result<(), String> {
        close_tab(0);
        open_tab(app, 0, url, cookies)
    }

    /// Вкладка входа (id 0); у неё свой профиль, поэтому куки берём именно у неё.
    fn login_view(f: impl FnOnce(&WebView)) {
        B.with(|b| {
            if let Some(br) = b.borrow().as_ref() {
                if let Some(v) = br.views.iter().find(|v| v.id == 0) {
                    f(&v.wv);
                }
            }
        });
    }

    /// Делает вкладку активной (остальные прячем при следующей синхронизации).
    pub fn show_tab(id: i32) {
        B.with(|b| {
            let mut g = b.borrow_mut();
            let Some(br) = g.as_mut() else { return };
            if br.active == id {
                return;
            }
            br.active = id;
            for v in &br.views {
                let on = v.id == id && br.visible;
                let _ = v.wv.set_visible(on);
                if on {
                    let r = br.rect;
                    let _ = v.wv.set_bounds(Rect {
                        position: LogicalPosition::new(r.0 as f64, r.1 as f64).into(),
                        size: LogicalSize::new(r.2.max(1.0) as f64, r.3.max(1.0) as f64).into(),
                    });
                }
            }
        });
    }

    pub fn close_tab(id: i32) {
        B.with(|b| {
            let mut g = b.borrow_mut();
            let Some(br) = g.as_mut() else { return };
            if let Some(i) = br.views.iter().position(|v| v.id == id) {
                let v = br.views.remove(i);
                let _ = v.wv.set_visible(false);
                let _ = v.wv.load_url("about:blank");
                drop(v);
            }
            if br.active == id {
                br.active = -1;
            }
        });
    }

    fn with_active(f: impl FnOnce(&WebView)) {
        B.with(|b| {
            if let Some(br) = b.borrow().as_ref() {
                if let Some(v) = br.views.iter().find(|v| v.id == br.active) {
                    f(&v.wv);
                }
            }
        });
    }

    pub fn load(url: &str) {
        with_active(|wv| {
            let _ = wv.load_url(url);
        });
    }

    pub fn script(js: &str) {
        with_active(|wv| {
            let _ = wv.evaluate_script(js);
        });
    }

    pub fn reload() {
        with_active(|wv| {
            let _ = wv.reload();
        });
    }

    /// Положение и видимость берём из окна Slint.
    pub fn sync(app: &AppWindow, show: bool) {
        B.with(|b| {
            let mut g = b.borrow_mut();
            let Some(br) = g.as_mut() else { return };
            let r = (app.get_browser_x(), app.get_browser_y(), app.get_browser_w(), app.get_browser_h());
            let moved = r != br.rect;
            br.rect = r;
            let changed_vis = show != br.visible;
            br.visible = show;
            for v in &br.views {
                let on = show && v.id == br.active;
                if on && (moved || changed_vis) {
                    let _ = v.wv.set_bounds(Rect {
                        position: LogicalPosition::new(r.0 as f64, r.1 as f64).into(),
                        size: LogicalSize::new(r.2.max(1.0) as f64, r.3.max(1.0) as f64).into(),
                    });
                }
                if changed_vis || !on {
                    let _ = v.wv.set_visible(on);
                }
            }
            if changed_vis && !show {
                if let Some(v) = br.views.first() {
                    let _ = v.wv.focus_parent();
                }
            }
        });
    }

    /// Куки funpay.com из браузера (вход через сайт).
    pub fn funpay_cookies() -> Vec<(String, String)> {
        let mut out = Vec::new();
        login_view(|wv| {
            if let Ok(v) = wv.cookies_for_url("https://funpay.com/") {
                out = v.into_iter().map(|c| (c.name().to_string(), c.value().to_string())).collect();
            }
        });
        out
    }

    static UA: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

    /// Убирает куки funpay.com из окна входа (только из его приватного профиля; профиль
    /// мини-браузера с сессией текущего аккаунта не трогаем).
    pub fn forget_funpay() {
        login_view(|wv| {
            if let Ok(list) = wv.cookies() {
                for c in list.iter().filter(|c| is_funpay(c)) {
                    delete_both(wv, c);
                }
            }
        });
    }

    pub fn user_agent() -> String {
        UA.lock().unwrap().clone()
    }

    /// Спросить у страницы входа, как браузер представляется сайту (ответ придёт позже).
    pub fn request_ua() {
        B.with(|b| {
            if let Some(br) = b.borrow().as_ref() {
                if let Some(v) = br.views.iter().find(|v| v.id == 0) {
                    let _ = v.wv.evaluate_script_with_callback("navigator.userAgent", |r| {
                        let ua: String = serde_json::from_str(&r).unwrap_or_default();
                        if !ua.is_empty() {
                            *UA.lock().unwrap() = ua;
                        }
                    });
                }
            }
        });
    }

    /// Загрузить адрес во вкладку id.
    pub fn load_tab(id: i32, url: &str) {
        B.with(|b| {
            if let Some(br) = b.borrow().as_ref() {
                if let Some(v) = br.views.iter().find(|v| v.id == id) {
                    let _ = v.wv.load_url(url);
                }
            }
        });
    }

    pub fn clear_cookies() {
        B.with(|b| {
            if let Some(br) = b.borrow().as_ref() {
                for v in &br.views {
                    if let Ok(list) = v.wv.cookies() {
                        for c in &list {
                            delete_both(&v.wv, c);
                        }
                    }
                }
                for v in &br.views {
                    let _ = v.wv.load_url("about:blank");
                }
            }
        });
    }

    /// Проверяем, установлен ли WebView2 Runtime. Способ из документации Microsoft:
    /// запись EdgeUpdate с непустым полем pv. Иначе встроенный браузер не поднимется.
    pub fn available() -> bool {
        use once_cell::sync::OnceCell;
        static CACHE: OnceCell<bool> = OnceCell::new();
        *CACHE.get_or_init(webview2_installed)
    }

    fn webview2_installed() -> bool {
        use winreg::enums::*;
        use winreg::RegKey;
        const GUID: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
        let spots = [
            (HKEY_LOCAL_MACHINE, format!("SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{GUID}")),
            (HKEY_LOCAL_MACHINE, format!("SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\{GUID}")),
            (HKEY_CURRENT_USER, format!("SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\{GUID}")),
        ];
        for (root, path) in spots {
            if let Ok(key) = RegKey::predef(root).open_subkey(&path) {
                if let Ok(pv) = key.get_value::<String, _>("pv") {
                    let pv = pv.trim();
                    if !pv.is_empty() && pv != "0.0.0.0" {
                        return true;
                    }
                }
            }
        }
        false
    }
}

#[cfg(not(windows))]
mod imp {
    use crate::AppWindow;
    pub fn open(_app: &AppWindow, url: &str, _cookies: &[(String, String)]) -> Result<(), String> {
        crate::sys::open_external(url);
        Err("external".into())
    }
    pub fn open_tab(_app: &AppWindow, _id: i32, url: &str, _cookies: &[(String, String)]) -> Result<(), String> {
        crate::sys::open_external(url);
        Err("external".into())
    }
    pub fn show_tab(_id: i32) {}
    pub fn close_tab(_id: i32) {}
    pub fn load(url: &str) {
        crate::sys::open_external(url);
    }
    pub fn script(_js: &str) {}
    pub fn reload() {}
    pub fn sync(_app: &AppWindow, _show: bool) {}
    pub fn funpay_cookies() -> Vec<(String, String)> {
        vec![]
    }
    pub fn clear_cookies() {}
    pub fn forget_funpay() {}
    pub fn user_agent() -> String {
        String::new()
    }
    pub fn load_tab(_id: i32, _url: &str) {}
    pub fn request_ua() {}
    pub fn available() -> bool {
        false
    }
}

pub use imp::*;
