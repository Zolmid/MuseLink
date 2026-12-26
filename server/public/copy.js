"use strict";

function bindCopyButton(button, text, copied, showManual) {
  const label = button.querySelector("span");
  const initial = label.textContent;
  let reset, attempt = 0;

  function feedback(done) {
    button.toggleAttribute("data-copied", done);
    label.textContent = done ? copied : initial;
  }

  button.onclick = async () => {
    const current = ++attempt;
    clearTimeout(reset);
    let done = false;
    try {
      await navigator.clipboard.writeText(text);
      done = true;
    } catch {
      // Clipboard access can be unavailable or denied.
    }
    if (current !== attempt || !button.isConnected) return;
    feedback(done);
    showManual(!done);
    if (done) reset = setTimeout(() => feedback(false), 2400);
  };
  button.hidden = false;
}

for (const example of document.querySelectorAll(".example")) {
  const quote = example.querySelector("blockquote");
  const button = example.querySelector("button.copy[data-copied]");
  if (!quote || !button) continue;
  const copied = button.dataset.copied;
  button.removeAttribute("data-copied");
  bindCopyButton(button, quote.textContent.trim(), copied, visible => {
    if (visible) window.getSelection()?.selectAllChildren(quote);
  });
}
