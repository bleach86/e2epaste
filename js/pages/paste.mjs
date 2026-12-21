// View-paste page (paste.html.j2). Rebuilds the key from the link (and the
// password, if any), opens the paste through /api/open (which counts the
// view), then decrypts in the browser.
//
// The page holds no paste content: for v3 pastes the server only sends it
// after checking an access proof derived from the full link and password, so
// a wrong password or a broken link uses no view.

import {
  base64ToArrayBuffer,
  decodeDetails,
  decryptFile,
  decryptPart,
  FILE_BYTES_CEILING,
  getPasteSecrets,
  linkHasPassword,
  TEXT_SLACK_BYTES,
  TooLargeError,
} from "../crypto.mjs";
import { deleteTokenFor } from "../delete_tokens.mjs";
import { AUTO, effectiveLanguage, hljs, languageName } from "../highlight.mjs";
import { copyText, cryptoAvailable, readPageData, showCopyFailed } from "../ui.mjs";

// Details only; the encrypted content comes from /api/open. The limits
// (max_paste_bytes, max_file_bytes) bound what the parts may inflate to: the
// server only checked their encrypted sizes.
const { paste, limits } = readPageData();
const linkHash = window.location.hash.substring(1);
// v4 links say whether there's a password, so the server doesn't know;
// older pastes told the server.
const hasPassword = paste.version >= 4 ? linkHasPassword(linkHash) : paste.has_password;

// File extensions for "Download", by syntax-highlighting language.
const EXTENSIONS = {
  bash: "sh", c: "c", cpp: "cpp", csharp: "cs", css: "css", diff: "diff", go: "go", graphql: "graphql",
  ini: "ini", java: "java", javascript: "js", json: "json", kotlin: "kt", less: "less", lua: "lua",
  makefile: "mk", markdown: "md", objectivec: "m", perl: "pl", php: "php", "php-template": "php",
  python: "py", "python-repl": "py", r: "r", ruby: "rb", rust: "rs", scss: "scss", shell: "sh", sql: "sql",
  swift: "swift", typescript: "ts", vbnet: "vb", wasm: "wat", xml: "xml", yaml: "yaml",
};

const viewArea = document.getElementById("view-area");
const codeView = document.getElementById("code-view");
const gutter = document.getElementById("code-gutter");
const titleEl = document.getElementById("paste-title");
const copyButton = document.getElementById("copy-paste-btn");
const downloadButton = document.getElementById("download-paste-btn");
const wrapButton = document.getElementById("wrap-btn");
const passwordInput = document.getElementById("password-input");
const passwordSubmit = document.getElementById("submit-password-btn");
const passwordError = document.getElementById("password-error");
const attachmentButton = document.getElementById("download-link");
const downloadStatus = document.getElementById("download-status");

// Key and IV for this paste, set once decryption succeeds.
let pasteSecrets = null;
// The response from /api/open, once a view has been counted. Kept so a wrong
// password on an old (v1/v2) paste, which opens without a proof, can be
// retried without using another view.
let opened = null;
let pasteText = "";
let pasteTitle = "";
let fileName = null;
// The language the paste is highlighted in (chosen, or guessed for "Auto-
// detect"), or null for plain text.
let pasteLanguage = null;
let passwordModal;
// Whether the password dialog has finished opening. Bootstrap ignores hide()
// until then, which a quick unlock (say, by a password manager) could hit.
let passwordModalOpen = false;

// --- Showing the text ------------------------------------------------------

// Longer text (in characters) is shown plain at once, in blocks of lines,
// and highlighted in a worker (highlight-worker.mjs), then coloured a block
// at a time, what's on screen first. On a phone, highlighting 1 MB in one go
// freezes the page for seconds: about half is highlight.js, half the browser
// laying out the result. The blocks have content-visibility: auto, so ones
// off screen aren't laid out until they're scrolled to.
const DIRECT_HIGHLIGHT_MAX = 100_000;
const LINES_PER_BLOCK = 200;
// Main-thread time per frame for swapping in highlighted blocks.
const SLICE_MS = 8;

let sourceShown = false;

// Fills the source view, once: highlighted, or plain text for no language.
function showSource() {
  if (sourceShown) {
    return;
  }
  sourceShown = true;
  if (pasteText.length > DIRECT_HIGHLIGHT_MAX) {
    showInBlocks(pasteText, pasteLanguage);
  } else if (pasteLanguage) {
    // highlight.js escapes the text; its output is safe as HTML.
    viewArea.innerHTML = hljs.highlight(pasteText, { language: pasteLanguage, ignoreIllegals: true }).value;
  } else {
    viewArea.textContent = pasteText;
  }
}

function showInBlocks(text, language) {
  const lines = text.split("\n");
  const blocks = [];
  for (let i = 0; i < lines.length; i += LINES_PER_BLOCK) {
    const end = Math.min(i + LINES_PER_BLOCK, lines.length);
    const block = document.createElement("span");
    block.className = "code-block";
    // Its height until it's laid out, so the scrollbar is about right.
    block.style.containIntrinsicBlockSize = `auto ${end - i}lh`;
    block.textContent = lines.slice(i, end).join("\n") + (end < lines.length ? "\n" : "");
    blocks.push(block);
  }
  viewArea.replaceChildren(...blocks);
  fitLongestLine(lines, blocks);
  if (!language) {
    return;
  }

  const worker = new Worker(new URL("../highlight-worker.mjs", import.meta.url), { type: "module" });
  worker.onmessage = ({ data: highlighted }) => {
    worker.terminate();
    if (highlighted.length === blocks.length) {
      colourBlocks(blocks, highlighted);
    }
  };
  // The plain text stays: still readable, just not coloured.
  worker.onerror = (e) => {
    console.error("Highlighting failed", e);
    worker.terminate();
  };
  worker.postMessage({ text, language, linesPerBlock: LINES_PER_BLOCK });
}

// Makes the text as wide as its longest line, so a long line scrolls into
// view. The blocks can't do that themselves: a content-visibility: auto
// element doesn't count towards its scroll container's width. The width is
// estimated in characters first (a tab as 4), then corrected from the
// blocks' real widths as they're laid out (wide characters, say).
function fitLongestLine(lines, blocks) {
  let columns = 0;
  for (const line of lines) {
    columns = Math.max(columns, line.length + 3 * (line.split("\t").length - 1));
  }
  let widest = 0;
  const update = () => viewArea.style.setProperty("--longest-line", `max(${columns}ch, ${widest}px)`);
  update();
  const observer = new ResizeObserver((entries) => {
    let width = widest;
    for (const entry of entries) {
      width = Math.max(width, entry.borderBoxSize[0].inlineSize);
    }
    if (width > widest) {
      widest = width;
      update();
    }
  });
  blocks.forEach((block) => observer.observe(block));
}

// Swaps in each block's highlighted HTML (from highlight.js, which escapes
// the text), a time slice per frame: blocks on screen first, then the rest
// from the top.
function colourBlocks(blocks, highlighted) {
  const pending = new Map(blocks.map((block, i) => [block, i]));
  const onScreen = new Set();
  const observer = new IntersectionObserver((entries) => {
    for (const entry of entries) {
      if (entry.isIntersecting) {
        onScreen.add(entry.target);
      } else {
        onScreen.delete(entry.target);
      }
    }
  });
  blocks.forEach((block) => observer.observe(block));

  const colour = (block) => {
    block.innerHTML = highlighted[pending.get(block)];
    pending.delete(block);
  };
  const step = () => {
    const start = performance.now();
    for (const block of onScreen) {
      if (pending.has(block)) {
        colour(block);
      }
    }
    for (const block of pending.keys()) {
      if (performance.now() - start > SLICE_MS) {
        break;
      }
      colour(block);
    }
    if (pending.size > 0) {
      requestAnimationFrame(step);
    } else {
      observer.disconnect();
    }
  };
  requestAnimationFrame(step);
}

// --- Decrypting -----------------------------------------------------------

// `syntax` is the paste's chosen language, or "auto" to guess it.
function showText(text, syntax) {
  pasteText = text;

  // One number per line; a trailing newline doesn't start a visible line.
  let lines = text.split("\n").length;
  if (text.endsWith("\n") && lines > 1) {
    lines -= 1;
  }
  gutter.textContent = Array.from({ length: lines }, (_, i) => i + 1).join("\n");

  pasteLanguage = effectiveLanguage(syntax, text);
  if (pasteLanguage) {
    viewArea.className = `hljs language-${pasteLanguage}`;
  }
  if (syntax === AUTO) {
    document.getElementById("language-name").textContent = pasteLanguage
      ? `${languageName(pasteLanguage)} (detected)`
      : "Plain text";
  } else if (paste.version >= 4) {
    // The server only knows v4 pastes as "auto". The decrypted name is only
    // shown if it's a language this page knows: anything else is shown as
    // plain text, which is how it's highlighted.
    document.getElementById("language-name").textContent = hljs.getLanguage(syntax)
      ? languageName(syntax)
      : "Plain text";
  }

  if (pasteLanguage === "markdown") {
    markdownToggle.hidden = false;
    // Rendered by default when the creator chose Markdown; a guess might be
    // wrong, so then it starts as source. Rendered, the source is only
    // filled in (and highlighted) if it's asked for.
    if (syntax === "markdown") {
      codeView.hidden = true;
      switchMarkdown("rendered");
      return;
    }
  }
  showSource();
}

// --- Markdown ---------------------------------------------------------------

const markdownToggle = document.getElementById("markdown-toggle");
const markdownView = document.getElementById("markdown-view");
let markdownRendered = false;

async function showMarkdown(view) {
  const rendered = view === "rendered";
  if (rendered && !markdownRendered) {
    // Loaded only for Markdown pastes.
    const { renderMarkdown } = await import(/* webpackChunkName: "markdown" */ "../markdown.mjs");
    markdownView.replaceChildren(renderMarkdown(pasteText));
    for (const code of markdownView.querySelectorAll("pre code[class^='language-']")) {
      const language = code.className.slice("language-".length);
      if (hljs.getLanguage(language)) {
        code.innerHTML = hljs.highlight(code.textContent, { language, ignoreIllegals: true }).value;
        code.classList.add("hljs");
      }
    }
    markdownRendered = true;
  }
  if (!rendered) {
    showSource();
  }
  markdownView.hidden = !rendered;
  codeView.hidden = rendered;
  wrapButton.hidden = rendered;
  for (const button of markdownToggle.querySelectorAll("button")) {
    button.setAttribute("aria-pressed", String(button.dataset.view === view));
  }
}

// showMarkdown, but a failure (say, the Markdown chunk not loading on a
// flaky connection) says so and leaves the source showing, rather than a
// toggle that does nothing.
function switchMarkdown(view) {
  const error = document.getElementById("markdown-error");
  error.hidden = true;
  showMarkdown(view).catch((e) => {
    console.error("Failed to render Markdown", e);
    error.hidden = false;
    showSource();
    markdownView.hidden = true;
    codeView.hidden = false;
    wrapButton.hidden = false;
    for (const button of markdownToggle.querySelectorAll("button")) {
      button.setAttribute("aria-pressed", String(button.dataset.view === "source"));
    }
  });
}

markdownToggle.addEventListener("click", (event) => {
  const button = event.target.closest("button[data-view]");
  if (button) {
    switchMarkdown(button.dataset.view);
  }
});

// Why /api/open refused: "wrong-key" (link or password), "not-found",
// "rate-limited" (with `retryAfter` seconds), "network" (no answer at all),
// "cut-off" (part of the paste, so the view is used) or "failed".
class OpenError extends Error {
  constructor(kind, retryAfter = null) {
    super(`Opening the paste failed: ${kind}`);
    this.kind = kind;
    this.retryAfter = retryAfter;
  }
}

async function requestOpen(proof) {
  let response;
  try {
    response = await fetch(`/api/open/${paste.id}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ proof: proof ?? null }),
    });
  } catch {
    // fetch only throws when there was no response (offline, DNS, a blocked
    // request): nothing to do with the link, so don't blame the link.
    throw new OpenError("network");
  }
  if (response.ok) {
    try {
      return await response.json();
    } catch {
      throw new OpenError("cut-off");
    }
  }
  const kinds = { 403: "wrong-key", 404: "not-found", 429: "rate-limited" };
  const body = await response.json().catch(() => ({}));
  throw new OpenError(kinds[response.status] ?? "failed", body.retry_after ?? null);
}

// "4 minutes", "30 seconds"
function waitText(seconds) {
  const minutes = Math.ceil(seconds / 60);
  return seconds < 90 ? `${seconds} seconds` : `${minutes} minutes`;
}

// Throws an OpenError, a TooLargeError for content that inflates to more
// than the site allows, or another error if the link or password is wrong.
async function decrypt(password) {
  let secrets;
  if (paste.version >= 3) {
    // The key and access proof come first: the server only sends the paste
    // to a browser that proves it has the full link and password. A
    // malformed link throws here, before anything is asked of the server.
    secrets = await getPasteSecrets(paste, linkHash, hasPassword, password);
    opened ??= await requestOpen(secrets.accessProof);
  } else {
    // v1/v2 keys need the key fragment the server sends with the paste.
    opened ??= await requestOpen(null);
    secrets = await getPasteSecrets({ ...paste, key_fragment: opened.key_fragment }, linkHash, hasPassword, password);
  }

  // The text and file name are decrypted before anything is shown: a part
  // that inflates to more than the site allows throws TooLargeError, and the
  // page shows that alone rather than a paste with a piece missing.
  const text = new TextDecoder().decode(
    await decryptPart(secrets, "text", base64ToArrayBuffer(opened.content), {
      maxBytes: limits.max_paste_bytes + TEXT_SLACK_BYTES,
    }),
  );
  if (opened.file_name) {
    const nameBytes = await decryptPart(secrets, "file-name", base64ToArrayBuffer(opened.file_name));
    fileName = new TextDecoder().decode(nameBytes);
  }
  pasteSecrets = secrets;

  // v3 titles are encrypted, so the server leaves the heading as a
  // placeholder; v4 ones come with the language. A title that won't decrypt
  // shouldn't stop the paste itself from showing.
  let syntax = paste.syntax;
  if (paste.version >= 3) {
    let title = "";
    try {
      const bytes = await decryptPart(secrets, "title", base64ToArrayBuffer(opened.title));
      if (paste.version >= 4) {
        ({ title, syntax } = decodeDetails(bytes));
      } else {
        title = new TextDecoder().decode(bytes);
      }
    } catch (e) {
      console.error("Failed to decrypt title", e);
    }
    pasteTitle = title;
    titleEl.textContent = title || "Untitled";
  } else {
    pasteTitle = opened.title;
  }
  showText(text, syntax);

  if (fileName !== null) {
    document.getElementById("attachment-name").textContent = fileName;
    document.getElementById("attachment-section").hidden = false;
  }

  showViews(opened.views);
  document.getElementById("total-views").textContent = opened.total_views;
  // Opening it may have started its delete-after-opening timer.
  if (opened.expires) {
    document.getElementById("expire-date").textContent = `Expires in ${timeUntil(opened.expires)}`;
  }
  document.getElementById("timer-chip").hidden = true;
  document.getElementById("decrypted-notice").hidden = false;
  copyButton.disabled = false;
  downloadButton.disabled = false;

  // Just an attachment: nothing to show, copy or wrap.
  if (text === "" && opened.file_name) {
    for (const id of ["content-panel", "language-chip", "copy-paste-btn", "download-paste-btn", "wrap-btn"]) {
      document.getElementById(id).hidden = true;
    }
  }
}

// For errors other than a wrong link or password.
function showOpenError(error) {
  if (error instanceof TooLargeError) {
    document.getElementById("too-large-error").hidden = false;
    return;
  }
  const messages = {
    "not-found": "This paste doesn't exist any more. It may have expired, been deleted, or reached its view limit.",
    "rate-limited": `Too many failed attempts to open pastes from your network. Please try again in ${waitText(
      error.retryAfter ?? 60,
    )}.`,
    network: "The paste couldn't be fetched. Check your connection and reload the page.",
    "cut-off":
      "The connection dropped while the paste was arriving, which used one of its views. Reload the page to try again, if it has any left.",
  };
  document.getElementById("open-error-text").textContent =
    messages[error.kind] ?? "The paste couldn't be opened. Please try again.";
  document.getElementById("open-error").hidden = false;
}

// --- Password prompt --------------------------------------------------------

// Whether an unlock is in progress. The button is disabled meanwhile, but
// Enter in the field isn't, and two attempts at once would both open the
// paste (using two views) before either knew the other had.
let unlocking = false;

function setUnlocking(busy) {
  unlocking = busy;
  passwordSubmit.disabled = busy;
  // Read-only rather than disabled, so the field keeps focus and a wrong
  // password can be selected for retyping.
  passwordInput.readOnly = busy;
  passwordSubmit.querySelector(".unlock-idle").classList.toggle("d-none", busy);
  passwordSubmit.querySelector(".unlock-busy").classList.toggle("d-none", !busy);
  passwordSubmit.querySelector(".unlock-busy").classList.toggle("d-inline-flex", busy);
}

// What to say when an unlock fails. Only a refused proof, or (for older
// pastes) text that won't decrypt, means the password is wrong: retyping it
// for anything else would use up views.
function unlockErrorText(error) {
  if (!(error instanceof OpenError) || error.kind === "wrong-key") {
    return "That password didn't work. Check it and try again.";
  }
  const messages = {
    "rate-limited": `Too many wrong attempts. Please try again in ${waitText(error.retryAfter ?? 60)}.`,
    network: "The paste couldn't be fetched. Check your connection and try again.",
    "cut-off":
      "The connection dropped while the paste was arriving, which used one of its views. Try again, if it has any left.",
  };
  return messages[error.kind] ?? "The paste couldn't be opened. Please try again.";
}

async function decryptWithPassword() {
  if (unlocking) {
    return;
  }
  // The server rejects a wrong password for v3 pastes (the access proof
  // doesn't match); for older ones it simply fails to decrypt.
  passwordError.hidden = true;
  setUnlocking(true);
  try {
    await decrypt(passwordInput.value.trim());
  } catch (e) {
    setUnlocking(false);
    if ((e instanceof OpenError && e.kind === "not-found") || e instanceof TooLargeError) {
      hidePasswordModal();
      showOpenError(e);
      return;
    }
    passwordError.textContent = unlockErrorText(e);
    passwordError.hidden = false;
    passwordInput.select();
    return;
  }

  setUnlocking(false);
  hidePasswordModal();
}

function hidePasswordModal() {
  if (passwordModalOpen) {
    passwordModal.hide();
  } else {
    document.getElementById("password-modal").addEventListener("shown.bs.modal", () => passwordModal.hide(), { once: true });
  }
}

function togglePasswordVisibility() {
  const button = document.getElementById("show-pass-button");
  const show = passwordInput.type === "password";
  passwordInput.type = show ? "text" : "password";
  button.setAttribute("aria-pressed", String(show));
  button.setAttribute("aria-label", show ? "Hide password" : "Show password");
  button.querySelector(".pw-show").classList.toggle("d-none", show);
  button.querySelector(".pw-hide").classList.toggle("d-none", !show);
  button.querySelector(".pw-hide").classList.toggle("d-inline-flex", show);
}

passwordSubmit.addEventListener("click", decryptWithPassword);
passwordInput.addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    decryptWithPassword();
  }
});
document.getElementById("show-pass-button").addEventListener("click", togglePasswordVisibility);

// --- Actions ----------------------------------------------------------------

copyButton.addEventListener("click", async () => {
  // The browser can refuse (no clipboard permission, or the page lost focus
  // while decrypting): then the button mustn't claim it copied.
  if (!(await copyText(pasteText))) {
    showCopyFailed(copyButton);
    return;
  }
  copyButton.querySelector(".copy-idle").classList.add("d-none");
  copyButton.querySelector(".copy-done").classList.replace("d-none", "d-inline-flex");
  setTimeout(() => {
    copyButton.querySelector(".copy-done").classList.replace("d-inline-flex", "d-none");
    copyButton.querySelector(".copy-idle").classList.remove("d-none");
  }, 2000);
});

function saveBlob(blob, name) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

downloadButton.addEventListener("click", () => {
  const base = (pasteTitle || "paste").replace(/[\\/:*?"<>|\x00-\x1f]+/g, "-").trim() || "paste";
  const ext = EXTENSIONS[pasteLanguage] ?? "txt";
  saveBlob(new Blob([pasteText], { type: "text/plain;charset=utf-8" }), `${base}.${ext}`);
});

wrapButton.addEventListener("click", () => {
  const wrap = !codeView.classList.contains("wrap");
  codeView.classList.toggle("wrap", wrap);
  wrapButton.setAttribute("aria-pressed", String(wrap));
});

function setAttachmentBusy(busy, status) {
  attachmentButton.disabled = busy;
  attachmentButton.querySelector(".dl-idle").classList.toggle("d-none", busy);
  attachmentButton.querySelector(".dl-busy").classList.toggle("d-none", !busy);
  attachmentButton.querySelector(".dl-busy").classList.toggle("d-inline-flex", busy);
  downloadStatus.textContent = status;
}

// Whether the attachment has been downloaded on the paste's last view. The
// server deletes the paste once it's told so, and another attempt would only
// get a 404.
let lastDownloadDone = false;

attachmentButton.addEventListener("click", async () => {
  if (lastDownloadDone) {
    return;
  }
  setAttachmentBusy(true, "Downloading encrypted file...");
  try {
    // The ticket came with this view, from /api/open.
    const res = await fetch(`/api/download-attachment/${paste.id}`, {
      headers: { "X-Download-Ticket": opened.download_ticket },
    });
    if (!res.ok) {
      const error = new Error(`HTTP ${res.status}`);
      error.status = res.status;
      throw error;
    }
    let file;
    if (paste.version >= 4) {
      // Decrypted chunk by chunk as it arrives.
      const total = Number(res.headers.get("Content-Length")) || 0;
      file = await decryptFile(res.body, pasteSecrets.key, pasteSecrets.iv, (received) => {
        if (total) {
          downloadStatus.textContent = `Downloading and decrypting... ${Math.floor((received / total) * 100)}%`;
        }
      });
    } else {
      setAttachmentBusy(true, "Decrypting...");
      // Pre-v4 attachments are deflated and come whole. A site that has
      // since turned attachments off still serves old ones.
      const decrypted = await decryptPart(pasteSecrets, "file", await res.arrayBuffer(), {
        maxBytes: limits.max_file_bytes ?? FILE_BYTES_CEILING,
      });
      file = new Blob([decrypted], { type: "application/octet-stream" });
    }
    saveBlob(file, fileName);
    if (opened.last_view) {
      lastDownloadDone = true;
      // The server only kept the file for this. If it doesn't hear, it
      // deletes it within the hour.
      fetch(`/api/attachment-saved/${paste.id}`, {
        method: "POST",
        headers: { "X-Download-Ticket": opened.download_ticket },
        keepalive: true,
      }).catch(() => {});
      setAttachmentBusy(false, "Downloaded. This was the paste's last view, so it can't be downloaded again.");
      attachmentButton.disabled = true;
    } else {
      setAttachmentBusy(false, "Encrypted attachment");
    }
  } catch (e) {
    console.error(e);
    setAttachmentBusy(false, downloadErrorText(e));
  }
});

function downloadErrorText(error) {
  if (error instanceof TooLargeError) {
    return "The attachment is larger than this site allows, so it wasn't saved.";
  }
  // The server only keeps the file for an hour after the last view, and the
  // ticket from opening the paste (a 403 without it) lasts as long.
  if (opened.last_view && (error.status === 403 || error.status === 404)) {
    return "Download failed: this was the paste's last view, and it has been deleted.";
  }
  if (error.status === 403) {
    return "The attachment can only be downloaded for an hour after opening the paste. Reload the page to open it again, which uses another view.";
  }
  if (error.status === 404) {
    return "Download failed: the attachment isn't there. The paste may have been deleted, or its upload was never finished.";
  }
  return "Download failed. Please try again.";
}

// --- Paste details ----------------------------------------------------------

function timeUntil(timestamp) {
  return durationText(Math.floor((timestamp - Date.now()) / 1000));
}

// "3 days", "10 minutes"
function durationText(seconds) {
  const units = [
    ["year", 31536000],
    ["month", 2592000],
    ["day", 86400],
    ["hour", 3600],
    ["minute", 60],
  ];
  // Use the largest unit that (nearly) fits, then round, so a fresh 3-day
  // paste says "3 days" rather than "2 days" (2 days 23 hours), and a 1-day
  // paste says "1 day" rather than "24 hours".
  for (const [unit, size] of units) {
    if (seconds >= size * 0.98) {
      const count = Math.round(seconds / size);
      return `${count} ${unit}${count === 1 ? "" : "s"}`;
    }
  }
  return "less than a minute";
}

function showViews(views) {
  const max = paste.max_views;
  document.getElementById("views").textContent = max
    ? `${views.toLocaleString()} of ${max.toLocaleString()} views`
    : `${views.toLocaleString()} ${views === 1 ? "view" : "views"}`;
  document.getElementById("final-view").hidden = !(max && views >= max);
}

document.getElementById("expire-date").textContent =
  paste.expires === null ? "Never expires" : `Expires in ${timeUntil(paste.expires)}`;

document.getElementById("paste-date").textContent = new Date(paste.timestamp * 1000).toLocaleDateString(
  "en-US",
  { year: "numeric", month: "short", day: "numeric" },
);

showViews(paste.views);

// Before the first view: the timer that view will start.
if (paste.delete_after_open && paste.views === 0) {
  document.getElementById("timer-text").textContent =
    `Deleted ${durationText(paste.delete_after_open)} after it's first opened`;
  document.getElementById("timer-chip").hidden = false;
}

// Ctrl/Cmd+A selects only the paste content (but still works in text fields).
document.addEventListener("keydown", (event) => {
  if ((event.ctrlKey || event.metaKey) && event.key === "a" && !event.target.closest("input, textarea")) {
    event.preventDefault();
    const range = document.createRange();
    range.selectNodeContents(viewArea);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  }
});

// The creator's browser kept the delete token (js/delete_tokens.mjs); the
// confirm page takes it from the hash, which isn't sent to the server.
const deleteToken = deleteTokenFor(paste.id);
if (deleteToken) {
  for (const link of [document.getElementById("delete-paste-btn"), document.getElementById("password-delete-link")]) {
    link.href = `/delete/${paste.id}#${deleteToken}`;
    link.hidden = false;
  }
}

// --- Start ------------------------------------------------------------------

function start() {
  if (hasPassword) {
    passwordModal = new bootstrap.Modal(document.getElementById("password-modal"));
    document.getElementById("password-modal").addEventListener("shown.bs.modal", () => {
      passwordModalOpen = true;
      passwordInput.focus();
    });
    passwordModal.show();
    return;
  }
  decrypt("").catch((e) => {
    console.error("Failed to open paste", e);
    if ((e instanceof OpenError && e.kind !== "wrong-key") || e instanceof TooLargeError) {
      showOpenError(e);
    } else {
      document.getElementById("decrypt-error").hidden = false;
    }
  });
}

// What opening the paste would cost, or null if nothing: a limited view, or
// starting its timer.
function openingCost() {
  const costs = [];
  const left = paste.max_views ? paste.max_views - paste.views : null;
  if (left === 1) {
    // Its timer doesn't matter: the last view deletes it anyway.
    return "Opening it here uses its last view, so it will be deleted and nobody else can open it.";
  }
  if (left) {
    costs.push(`Opening it here uses one of its ${left.toLocaleString()} remaining views.`);
  }
  if (paste.delete_after_open && paste.views === 0) {
    costs.push(
      `Nobody has opened it yet. Opening it starts its timer: it's deleted ${durationText(paste.delete_after_open)} later.`,
    );
  }
  return costs.length ? costs.join(" ") : null;
}

const cost = deleteToken ? openingCost() : null;
if (!cryptoAvailable()) {
  // Plain-HTTP page: the banner from layout.html.j2 explains. Nothing is
  // decrypted, so no view is used up.
} else if (cost) {
  // This browser created the paste: checking the link shouldn't burn it.
  document.getElementById("owner-prompt-text").textContent = cost;
  document.getElementById("owner-delete-link").href = `/delete/${paste.id}#${deleteToken}`;
  document.getElementById("owner-prompt").hidden = false;
  document.getElementById("owner-open-btn").addEventListener("click", () => {
    document.getElementById("owner-prompt").hidden = true;
    start();
  });
} else {
  start();
}
