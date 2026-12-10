// V-max Server sign-in and invite pages.
(function () {
  "use strict";
  const $ = (id) => document.getElementById(id);

  async function post(path, body) {
    const r = await fetch(path, {
      method: "POST",
      headers: { "content-type": "application/json", "x-vmax": "1" },
      body: JSON.stringify(body),
      credentials: "same-origin",
    });
    const d = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(d.error || "HTTP " + r.status);
    return d;
  }

  // Where to go after signing in: a path on this site only.
  function nextPath() {
    const n = new URLSearchParams(location.search).get("next") || "/app";
    return n.startsWith("/") && !n.startsWith("//") && !n.includes("\\") ? n : "/app";
  }

  const login = $("login");
  if (login) {
    fetch("/api/auth/methods", { credentials: "same-origin" })
      .then((r) => r.json())
      .then((m) => {
        if (m.sso) {
          const a = $("sso");
          a.textContent = m.sso.label;
          a.href = "/auth/sso?next=" + encodeURIComponent(nextPath());
          a.hidden = false;
          $("intro").textContent = "Use your company account.";
          if (!m.password) login.hidden = true;
          else if (m.password_admins_only) {
            // Break-glass only: tucked away under a disclosure.
            $("pwbox").hidden = false;
            $("pwbox").append(login);
          }
        }
      })
      .catch(() => {});
    login.addEventListener("submit", async (e) => {
      e.preventDefault();
      $("err").textContent = "";
      const btn = login.querySelector("button");
      btn.disabled = true;
      try {
        await post("/api/login", { username: $("username").value.trim(), password: $("password").value });
        location.href = nextPath();
      } catch (x) {
        $("err").textContent = x.message;
        $("password").select();
      } finally {
        btn.disabled = false;
      }
    });
  }

  const invite = $("invite");
  if (invite) {
    const token = location.pathname.split("/").pop();
    // Keep the token out of the address bar and history once read.
    history.replaceState(null, "", "/invite/…");
    fetch("/api/invite?token=" + encodeURIComponent(token), { credentials: "same-origin" })
      .then((r) => r.json().then((d) => ({ ok: r.ok, d })))
      .then(({ ok, d }) => {
        if (!ok) { $("title").textContent = "Link not valid"; $("sub").textContent = d.error || "Ask your administrator for a new link."; return; }
        if (d.kind === "reset") {
          $("title").textContent = "Choose a new password";
          $("namerow").hidden = true;
        } else {
          $("title").textContent = "Welcome to V-max";
        }
        $("sub").textContent = "Account: " + d.username;
        invite.hidden = false;
        (d.kind === "reset" ? $("password") : $("name")).focus();
      })
      .catch(() => { $("sub").textContent = "Could not reach the server."; });
    invite.addEventListener("submit", async (e) => {
      e.preventDefault();
      $("err").textContent = "";
      if ($("password").value !== $("password2").value) { $("err").textContent = "The two passwords differ."; return; }
      const btn = invite.querySelector("button");
      btn.disabled = true;
      try {
        await post("/api/invite", { token, password: $("password").value, name: $("name").value.trim() });
        location.href = "/app";
      } catch (x) {
        $("err").textContent = x.message;
      } finally {
        btn.disabled = false;
      }
    });
  }

  const cli = $("cliapprove");
  if (cli) {
    const code = (new URLSearchParams(location.search).get("code") || "").toUpperCase();
    fetch("/api/cli/info?code=" + encodeURIComponent(code), { credentials: "same-origin" })
      .then((r) => r.json().then((d) => ({ ok: r.ok, d })))
      .then(({ ok, d }) => {
        if (!ok) { $("title").textContent = "Code not valid"; $("sub").textContent = d.error || ""; return; }
        $("sub").textContent = "A terminal (" + d.name + ") is asking to use V-max as you.";
        $("code").textContent = d.code;
        $("ask").hidden = false;
      });
    const answer = async (allow) => {
      $("err").textContent = "";
      try {
        await post("/api/cli/approve", { code, allow });
        $("ask").hidden = true;
        $("title").textContent = allow ? "Terminal allowed" : "Terminal denied";
        $("sub").textContent = allow ? "Go back to your terminal; it finishes signing in by itself." : "Nothing was allowed.";
      } catch (x) { $("err").textContent = x.message; }
    };
    $("allow").addEventListener("click", () => answer(true));
    $("deny").addEventListener("click", () => answer(false));
  }
})();
