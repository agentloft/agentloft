// What the browser has to do for the app on phones, before the app starts:
// the clipboard where the browser refuses it, and whether the on-screen
// keyboard is open where the app can't see it.
//
// The app (GPUI) draws on a canvas and types through one hidden textarea.
// It copies with `navigator.clipboard.writeText` and pastes, from a menu,
// with `navigator.clipboard.read`.

/** The textarea the app types through. */
const appInput = () => document.querySelector("body > textarea:not([id])");

// -- copy -------------------------------------------------------------------

/** Copy without `navigator.clipboard`, which only exists over HTTPS (and on
 *  this computer). Only works while a tap or key is being handled. */
function copyWithCommand(text) {
  let copied = false;
  const onCopy = (event) => {
    event.clipboardData.setData("text/plain", text);
    event.preventDefault();
    event.stopImmediatePropagation();
    copied = true;
  };
  addEventListener("copy", onCopy, true);
  try {
    document.execCommand("copy");
    if (copied) return true;
    // Some browsers only copy when something is selected.
    const before = document.activeElement;
    const box = document.createElement("textarea");
    box.id = "copy-box";
    box.readOnly = true;
    box.value = text;
    document.body.append(box);
    box.select();
    box.setSelectionRange(0, text.length);
    document.execCommand("copy");
    box.remove();
    before?.focus({ preventScroll: true });
    return copied;
  } finally {
    removeEventListener("copy", onCopy, true);
  }
}

// -- paste ------------------------------------------------------------------

const pasteScreen = document.getElementById("paste");
const pasteInput = document.getElementById("paste-input");
const pasteCancel = document.getElementById("paste-cancel");
/** Ends the paste being asked for: clipboard items, or none (cancelled). */
let endPaste = null;

/** One clipboard item, as `navigator.clipboard.read` gives them. Not a real
 *  `ClipboardItem`: those don't exist without HTTPS either. */
function clipboardItem(type, blob) {
  return { types: [type], getType: async () => blob };
}

function finishPaste(items) {
  const end = endPaste;
  if (!end) return;
  endPaste = null;
  pasteInput.value = "";
  pasteScreen.hidden = true;
  // Before the app gets the text: it pastes into the field in use.
  appInput()?.focus({ preventScroll: true });
  end(items);
}

/** Ask for the browser's own paste, which needs no permission. */
function askToPaste() {
  finishPaste([]);
  return new Promise((resolve) => {
    endPaste = resolve;
    pasteInput.value = "";
    pasteScreen.hidden = false;
    pasteInput.focus();
  });
}

pasteInput.addEventListener("paste", (event) => {
  event.preventDefault();
  const items = [];
  const text = event.clipboardData.getData("text/plain");
  if (text) items.push(clipboardItem("text/plain", new Blob([text])));
  // Files must be taken now: the list is emptied after this event.
  for (const file of event.clipboardData.files) {
    if (file.type.startsWith("image/")) items.push(clipboardItem(file.type, file));
  }
  finishPaste(items);
});
// A keyboard's own clipboard button types the text instead of pasting it.
pasteInput.addEventListener("input", () => {
  const text = pasteInput.value;
  if (text) finishPaste([clipboardItem("text/plain", new Blob([text]))]);
});
pasteInput.addEventListener("keydown", (event) => {
  if (event.key === "Escape") finishPaste([]);
});
pasteCancel.addEventListener("click", () => finishPaste([]));
pasteScreen.addEventListener("click", (event) => {
  if (event.target === pasteScreen) finishPaste([]);
});

function fixClipboard() {
  const own = navigator.clipboard;
  const clipboard = {
    writeText: async (text) => {
      if (!own) {
        if (!copyWithCommand(text)) console.warn("agentloft: clipboard copy failed");
        return;
      }
      try {
        await own.writeText(text);
      } catch (error) {
        if (!copyWithCommand(text)) console.warn("agentloft: clipboard copy failed", error);
      }
    },
    read: async () => {
      try {
        if (own?.read) return await own.read();
      } catch (error) {
        // Refused, by the person or by the page this one is framed in.
        if (error.name !== "NotAllowedError" && error.name !== "SecurityError") throw error;
      }
      return askToPaste();
    },
  };
  Object.defineProperty(navigator, "clipboard", { value: clipboard, configurable: true });
}

// -- the on-screen keyboard, in the website's frame ---------------------------

/** GPUI takes the keyboard for dismissed when the visual viewport is as tall
 *  as the page, and switches it off at the next touch. In a frame the two
 *  are always the same: with the keyboard open, the website makes the whole
 *  frame smaller. So every touch hid the keyboard. GPUI doesn't guess when
 *  the page's viewport says `interactive-widget=resizes-content` (which
 *  does nothing else in a frame): say so, except after the frame has grown
 *  back, when the keyboard really was dismissed and a tap must reopen it. */
function watchKeyboardInFrame() {
  const viewport = document.querySelector("meta[name=viewport]");
  const guess = viewport.content;
  const dontGuess = `${guess}, interactive-widget=resizes-content`;
  // Less is a browser's bars coming and going.
  const KEYBOARD = 100;
  let width = innerWidth;
  // The tallest since the keyboard closed, or the shortest since it opened.
  let height = innerHeight;
  let open = false;
  viewport.content = dontGuess;
  addEventListener("resize", () => {
    if (innerWidth !== width) {
      width = innerWidth;
      height = innerHeight;
    } else if (innerHeight < height - KEYBOARD) {
      open = true;
      height = innerHeight;
      viewport.content = dontGuess;
    } else if (innerHeight > height + KEYBOARD) {
      open = false;
      height = innerHeight;
      viewport.content = guess;
    } else {
      height = open ? Math.min(height, innerHeight) : Math.max(height, innerHeight);
    }
  });
}

// -- long presses -------------------------------------------------------------

/** The app does its own long press. Android's Chrome does one too, and it
 *  takes the focus from the app's textarea, which closes the keyboard just as
 *  the app offers Paste. A cancelled `touchstart` has none. */
function keepLongPresses() {
  addEventListener(
    "touchstart",
    (event) => {
      if (event.target instanceof HTMLCanvasElement && event.cancelable) event.preventDefault();
    },
    { capture: true, passive: false },
  );
}

export function prepareBrowser() {
  fixClipboard();
  keepLongPresses();
  if (window.top !== window.self) watchKeyboardInFrame();
}
