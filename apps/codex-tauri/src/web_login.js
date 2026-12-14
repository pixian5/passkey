// 网页登录独立于保险库主密码；桌面和扩展不会执行这条路径。
let sessionPromise;
let csrf = "";

export const getWebCsrf = () => csrf;

export function ensureWebSession() {
  if (sessionPromise) return sessionPromise;
  sessionPromise = (async () => {
    const response = await fetch("/api/session", { credentials: "same-origin", cache: "no-store" });
    const state = await response.json();
    if (!state.enabled) return;
    if (state.authenticated) {
      csrf = state.csrf;
      installLogout();
      return;
    }
    await new Promise((resolve) => {
      const overlay = document.createElement("div");
      overlay.className = "lock-overlay";
      const card = document.createElement("form");
      card.className = "lock-card";
      const title = document.createElement("h2");
      title.textContent = "登录 Pass";
      const username = document.createElement("input");
      username.placeholder = "用户名";
      username.autocomplete = "username";
      username.required = true;
      const password = document.createElement("input");
      password.placeholder = "登录密码";
      password.type = "password";
      password.autocomplete = "current-password";
      password.required = true;
      const submit = document.createElement("button");
      submit.type = "submit";
      submit.textContent = "登录";
      const error = document.createElement("p");
      error.className = "error";
      card.append(title, username, password, submit, error);
      overlay.append(card);
      document.body.append(overlay);
      username.focus();
      card.addEventListener("submit", async (event) => {
        event.preventDefault();
        submit.disabled = true;
        error.textContent = "";
        try {
          const result = await fetch("/api/login", { method: "POST", credentials: "same-origin",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ username: username.value, password: password.value }) });
          const body = await result.json();
          if (!result.ok) throw new Error(body.error || "登录失败");
          csrf = body.csrf;
          password.value = "";
          overlay.remove();
          installLogout();
          resolve();
        } catch (failure) {
          password.value = "";
          error.textContent = failure.message;
        } finally { submit.disabled = false; }
      });
    });
  })().catch((error) => { sessionPromise = undefined; throw error; });
  return sessionPromise;
}

function installLogout() {
  if (typeof document === "undefined" || document.getElementById("passWebLogout")) return;
  const button = document.createElement("button");
  button.id = "passWebLogout";
  button.type = "button";
  button.textContent = "退出登录";
  button.addEventListener("click", async () => {
    button.disabled = true;
    try {
      await fetch("/api/logout", { method: "POST", credentials: "same-origin",
        headers: { "x-pass-csrf": csrf } });
      csrf = "";
      location.reload();
    } catch { button.disabled = false; }
  });
  document.querySelector(".titlebar-right")?.append(button);
}

export function clearWebSession() { csrf = ""; sessionPromise = undefined; }
