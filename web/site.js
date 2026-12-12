// V-max website: theme toggle, quick-start picker, copy buttons.
(function () {
  "use strict";
  var root = document.documentElement;

  // Theme
  var toggle = document.querySelector("[data-theme-toggle]");
  function label() {
    var dark = root.getAttribute("data-theme") === "dark";
    toggle.setAttribute("aria-label", dark ? "Switch to light mode" : "Switch to dark mode");
  }
  if (toggle) {
    label();
    toggle.addEventListener("click", function () {
      var next = root.getAttribute("data-theme") === "dark" ? "light" : "dark";
      root.setAttribute("data-theme", next);
      try { localStorage.setItem("vmax-theme", next); } catch (e) {}
      label();
    });
  }

  // Quick start
  var REPO = "https://github.com/nemakir92/vmax";
  var INSTALL = "curl -fsSL https://raw.githubusercontent.com/nemakir92/vmax/main/install.sh | sh";
  var C = {
    "local/script": {
      cmd: [INSTALL, "vmax                # first run: pick a provider, paste your key, choose a model", "vmax doctor         # check providers, sandbox and config"],
      note: "Linux (x86_64, arm64) and macOS. On Windows, use WSL2. The installer checks the download's SHA-256 checksum and needs no sudo."
    },
    "local/brew": {
      cmd: ["brew install nemakir92/tap/vmax", "vmax"],
      note: "macOS and Linux with Homebrew. Upgrade with brew upgrade vmax."
    },
    "local/source": {
      cmd: ["git clone " + REPO + " && cd vmax", "cargo install --path crates/vmax-cli", "vmax"],
      note: "Needs Rust 1.91 or newer."
    },
    "vscode": {
      cmd: [INSTALL, "# then download vmax-vscode.vsix from the latest release and run:", "code --install-extension vmax-vscode.vsix"],
      note: "The extension runs vmax serve in your workspace, so it uses the same settings, keys, sandbox and rules as the terminal."
    },
    "team": {
      cmd: ["git clone " + REPO + " && cd vmax/deploy/aws", "cp terraform.tfvars.example terraform.tfvars   # your domain and email", "terraform init && terraform apply", "./vmax-aws add-user name@company.com", "", "# on each laptop, to use the team's models from the terminal:", "vmax login --server https://<your-address>"],
      note: "One server in your AWS account with single sign-on, a sandbox per person and shared keys with budgets. Start and stop it whenever you want."
    },
    "ci": {
      cmd: [INSTALL, 'vmax -p "Review this PR for bugs" --permission-mode plan --output-format json', 'vmax -p "Fix lint errors" --permission-mode accept-edits --allowed-tools "Bash(npm run lint:*)"'],
      note: "Headless runs never prompt: anything that would ask is denied unless a rule allows it. Ready-made pipelines are in examples/ci."
    }
  };
  var state = { where: "local", how: "script" };
  var out = document.getElementById("qs-cmd");
  var note = document.getElementById("qs-note");
  function render() {
    var key = state.where === "local" ? "local/" + state.how : state.where;
    var c = C[key];
    out.textContent = "";
    c.cmd.forEach(function (line, i) {
      if (i) out.appendChild(document.createTextNode("\n"));
      var hash = line.indexOf("#");
      if (hash === 0) {
        var s = document.createElement("span");
        s.className = "c";
        s.textContent = line;
        out.appendChild(s);
      } else if (hash > 0 && line.charAt(hash - 1) === " ") {
        out.appendChild(document.createTextNode(line.slice(0, hash)));
        var t = document.createElement("span");
        t.className = "c";
        t.textContent = line.slice(hash);
        out.appendChild(t);
      } else {
        out.appendChild(document.createTextNode(line));
      }
    });
    note.textContent = c.note;
    document.querySelectorAll("[data-only]").forEach(function (row) {
      row.hidden = row.getAttribute("data-only") !== state.where;
    });
    document.querySelectorAll(".opt").forEach(function (b) {
      var on = state[b.getAttribute("data-k")] === b.getAttribute("data-v");
      b.classList.toggle("is-on", on);
      b.setAttribute("aria-checked", on ? "true" : "false");
    });
  }
  if (out) {
    document.querySelectorAll(".opt").forEach(function (b) {
      b.addEventListener("click", function () {
        state[b.getAttribute("data-k")] = b.getAttribute("data-v");
        render();
      });
    });
    render();
  }

  // Copy: commands only, without the comments.
  document.querySelectorAll("[data-copy]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      var text = out.textContent
        .split("\n")
        .map(function (l) { return l.replace(/\s+#.*$/, "").replace(/^#.*$/, ""); })
        .filter(function (l) { return l.trim(); })
        .join("\n");
      function done(ok) {
        btn.textContent = ok ? "Copied" : "Press Ctrl+C";
        setTimeout(function () { btn.textContent = "Copy"; }, 1600);
      }
      if (navigator.clipboard && window.isSecureContext) {
        navigator.clipboard.writeText(text).then(function () { done(true); }, function () { done(false); });
      } else {
        done(false);
      }
    });
  });
})();
