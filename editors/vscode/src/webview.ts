// The chat page shell. Script and styles live in media/ and load under a strict
// Content-Security-Policy: no remote content, scripts only with this page's nonce.

export function chatHtml(cspSource: string, nonce: string, scriptUri: string, styleUri: string, logoUri: string): string {
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src ${cspSource} data:; style-src ${cspSource}; font-src ${cspSource}; script-src 'nonce-${nonce}';">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<link rel="stylesheet" href="${styleUri}">
</head>
<body>
<main id="log" aria-live="polite">
  <section id="empty">
    <img src="${logoUri}" alt="" width="56" height="56">
    <h2>What can I help with?</h2>
    <p>V-max reads your code, runs commands in a sandbox and asks before it changes anything.</p>
    <div class="examples">
      <button class="ex">Explain how this project is structured</button>
      <button class="ex">Find and fix the failing tests</button>
      <button class="ex">Review my uncommitted changes</button>
    </div>
    <p class="hint"><kbd>@</kbd> attach files · <kbd>/</kbd> commands · <kbd>Shift</kbd>+<kbd>Tab</kbd> switch mode · paste images</p>
  </section>
</main>
<div id="thinking" hidden><span class="star">✻</span> <span id="verb">Thinking</span>… <span id="elapsed"></span> <span class="dim">· esc to interrupt</span></div>
<footer>
  <div id="popup" role="listbox" hidden></div>
  <div id="box">
    <div id="ctx" hidden><button id="ctxToggle" title="Share the active file / selection with V-max"></button></div>
    <textarea id="input" rows="1" placeholder="Ask V-max to edit, explain or build…"></textarea>
    <div id="tools">
      <button id="mode" class="pill" title="Permission mode (Shift+Tab)"></button>
      <button id="at" class="icon" title="Attach a file (@)">@</button>
      <span class="grow"></span>
      <button id="effort" class="pill effort" title="Reasoning effort"></button>
      <button id="model" class="pill subtle" title="Change model"></button>
      <button id="send" class="send" title="Send (Enter)" aria-label="Send">↑</button>
    </div>
  </div>
  <div id="stats"></div>
</footer>
<script nonce="${nonce}" src="${scriptUri}"></script>
</body>
</html>`;
}
