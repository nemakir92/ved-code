// Ved Server sign-in and invite pages.
(function () {
  "use strict";
  const $ = (id) => document.getElementById(id);

  async function post(path, body) {
    const r = await fetch(path, {
      method: "POST",
      headers: { "content-type": "application/json", "x-ved": "1" },
      body: JSON.stringify(body),
      credentials: "same-origin",
    });
    const d = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(d.error || "HTTP " + r.status);
    return d;
  }

  const login = $("login");
  if (login) {
    login.addEventListener("submit", async (e) => {
      e.preventDefault();
      $("err").textContent = "";
      const btn = login.querySelector("button");
      btn.disabled = true;
      try {
        await post("/api/login", { username: $("username").value.trim(), password: $("password").value });
        location.href = "/app";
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
          $("title").textContent = "Welcome to Ved";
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
})();
