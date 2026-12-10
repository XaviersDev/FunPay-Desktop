// @name Авто-поднятие
// @author FunPay Tools
// @version 1.2
// @description Поднимает все ваши лоты сам. Умный режим поднимает ровно тогда, когда FunPay разрешает, по каждой игре отдельно.

var S = {
    mode: fpt.storage.get("mode") || "smart",          // smart или fixed
    minutes: Number(fpt.storage.get("minutes") || 60),
    toast: fpt.storage.get("toast") === "true",
    uid: "",                                           // аккаунт, чьи сроки загружены
    last: 0,                                           // время последней попытки, мс
    next: {},                                          // игра → когда можно снова, мс
    results: [],                                       // последние результаты по играм
    fails: 0,                                          // неудачные попытки подряд
};

// сроки и результаты у каждого аккаунта свои
function k(name) { return name + ":" + S.uid; }

function loadAccount() {
    var uid = String(fpt.funpay.userId() || "");
    if (!uid) return false;
    if (uid !== S.uid) {
        S.uid = uid;
        S.last = Number(fpt.storage.get(k("last")) || 0);
        S.next = fpt.storage.getJson(k("next"), {});
        S.results = fpt.storage.getJson(k("results"), []);
        S.fails = Number(fpt.storage.get(k("fails")) || 0);
    }
    return true;
}

function save() {
    fpt.storage.set("mode", S.mode);
    fpt.storage.set("minutes", String(S.minutes));
    fpt.storage.set("toast", String(S.toast));
    if (!S.uid) return;
    fpt.storage.set(k("last"), String(S.last));
    fpt.storage.setJson(k("next"), S.next);
    fpt.storage.setJson(k("results"), S.results);
    fpt.storage.set(k("fails"), String(S.fails));
}

function two(n) { return (n < 10 ? "0" : "") + n; }
function clock(ms) { var d = new Date(ms); return two(d.getHours()) + ":" + two(d.getMinutes()); }
function plural(n, a, b, c) {
    var m10 = n % 10, m100 = n % 100;
    return n + " " + (m10 === 1 && m100 !== 11 ? a : m10 >= 2 && m10 <= 4 && (m100 < 10 || m100 >= 20) ? b : c);
}

// когда пора снова
function dueAt() {
    if (S.mode === "fixed") return Math.max(S.last + S.minutes * 60000, S.next.retry || 0);
    var keys = Object.keys(S.next);
    if (!keys.length) return 0;
    var min = Infinity;
    keys.forEach(function (k) { if (S.next[k] < min) min = S.next[k]; });
    return min;
}

var busy = false;
function raise(manual) {
    if (busy) return;
    if (!loadAccount()) {
        if (manual) fpt.app.toast("Нет связи с аккаунтом FunPay");
        return;
    }
    busy = true;
    S.last = Date.now();
    fpt.app.log(manual ? "Поднимаю лоты по кнопке" : "Пора поднимать лоты");
    // в обоих режимах пропускаем игры, у которых срок FunPay ещё не наступил
    var now = Date.now(), skip = [];
    if (!manual) {
        Object.keys(S.next).forEach(function (g) { if (/^\d+$/.test(g) && S.next[g] > now) skip.push(g); });
    }
    var res = fpt.lots.raiseAll(skip);
    busy = false;
    if (!res) {
        S.fails++;
        // растущая пауза: 5, 10, 20, 40, 60 минут; срок переносим и самим играм, которые пора было поднять
        var delay = Math.min(5 * Math.pow(2, S.fails - 1), 60) * 60000;
        var at = Date.now() + delay;
        Object.keys(S.next).forEach(function (g) { if (S.next[g] <= now) S.next[g] = at; });
        S.next.retry = at;
        delete S.next.empty;
        fpt.app.log("Не получилось поднять лоты: " + (fpt.lastError() || "нет ответа FunPay") + ". Следующая попытка в " + clock(at));
        save();
        render();
        return;
    }
    S.fails = 0;
    var raised = 0;
    var kept = {};
    skip.forEach(function (g) { kept[g] = S.next[g]; });
    S.next = kept;
    var old = {};
    S.results.forEach(function (r) { if (r.game) old[r.game] = r; });
    var fresh = res.map(function (r) {
        // без wait (ошибка раздела, лимит и т.п.) откладываем игру на 20 минут, а не на полминуты
        var waitMs = r.status === "error" && !r.wait ? 20 * 60000 : Math.max(30, r.wait || 0) * 1000;
        S.next[r.game] = Date.now() + waitMs + 10000;
        if (r.status === "raised") raised++;
        fpt.app.log(r.title + ": " + (r.status === "raised" ? "поднято" : r.status === "wait" ? "FunPay просит подождать, следующая попытка в " + clock(S.next[r.game]) : "ошибка, " + (r.msg || "нет ответа")));
        return { game: r.game, title: r.title, status: r.status, msg: r.msg, at: Date.now(), next: S.next[r.game] };
    });
    // в списке результатов оставляем и игры, которые в этот раз пропустили
    S.results = fresh.concat(skip.map(function (g) { return old[g]; }).filter(Boolean));
    if (!res.length && !skip.length) S.next = { empty: Date.now() + 30 * 60000 };
    save();
    if (raised) {
        fpt.app.log("Подняты лоты: " + plural(raised, "категория", "категории", "категорий"));
        if (S.toast || manual) fpt.app.toast("Лоты подняты: " + plural(raised, "категория", "категории", "категорий"));
    } else if (manual) {
        fpt.app.toast(res.length ? "FunPay пока не даёт поднять, попробую позже" : "Нет лотов для поднятия");
    }
    render();
}

function tick() {
    if (!loadAccount()) return;
    if (Date.now() >= dueAt()) raise(false);
}

// ---------------- настройки
function render() {
    fpt.ui.setState("mode", S.mode === "fixed" ? "1" : "0");
    fpt.ui.setState("minutes", String(S.minutes));
    fpt.ui.setState("toast", String(S.toast));
    var due = dueAt();
    var rows = S.results.map(function (r) {
        var st = r.status === "raised" ? "поднято в " + clock(r.at)
            : r.status === "wait" ? "можно в " + clock(r.next)
            : "ошибка: " + (r.msg || "нет ответа");
        return { type: "Row", children: [
            { type: "Text", text: r.title, bold: true },
            { type: "Text", text: st, color: r.status === "error" ? "#E5484D" : "#7A8699" },
        ] };
    });
    var ui = { type: "Column", children: [
        { type: "Text", text: due > Date.now() ? "Следующее поднятие в " + clock(due) : "Подниму при следующей проверке", color: "#7A8699" },
        { type: "Spacer", size: 6 },
        { type: "Select", label: "Когда поднимать", stateKey: "mode", options: ["Умно: когда FunPay разрешит", "Через равные промежутки"], onChange: "window.setMode()" },
        S.mode === "fixed"
            ? { type: "Slider", label: "Каждые, минут", min: 15, max: 240, stateKey: "minutes", onChange: "window.setMinutes()" }
            : { type: "Spacer", size: 0 },
        { type: "Checkbox", text: "Сообщать, когда лоты подняты", stateKey: "toast", onChange: "window.setToast()" },
        { type: "Spacer", size: 6 },
        { type: "Button", text: "Поднять сейчас", busyText: "Запускаю...", onClick: "window.raiseNow()" },
    ] };
    if (rows.length) {
        ui.children.push({ type: "Divider" });
        ui.children.push({ type: "Text", text: "Последнее поднятие", bold: true });
        ui.children = ui.children.concat(rows);
    }
    fpt.ui.setSlot(PLUGIN_SLOT_KEY, ui);
}

window.setMode = function () {
    S.mode = fpt.ui.getState("mode") === "1" ? "fixed" : "smart";
    save();
    render();
};
window.setMinutes = function () {
    S.minutes = Math.max(15, Math.round(Number(fpt.ui.getState("minutes")) || 60));
    save();
    render();
};
window.setToast = function () {
    S.toast = fpt.ui.getState("toast") === "true";
    save();
};
window.raiseNow = function () { raise(true); };

loadAccount();
render();
setTimeout(tick, 8000);
setInterval(tick, 60000);
