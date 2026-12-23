// Refreshes the content, keeps the reader's place, and adds keys. The server writes the words.
(() => {
  const EVERY_MS = 5000;
  // Longer than the server waits for prices.
  const PATIENCE_MS = 15000;
  const GIVE_UP_AFTER = 5;
  const KEEP_SELECTION_FOR = 6;
  const content = document.getElementById("content");
  const stopped = document.getElementById("stopped");
  const said = document.getElementById("said");
  let timer = 0;
  let failures = 0;
  let busy = false;
  let postponed = 0;

  const headline = () => content.querySelector("h1")?.textContent ?? "";
  const rows = () => [...content.querySelectorAll("summary")].filter((s) => s.offsetParent);
  const idOf = (element) => element?.closest?.("details")?.dataset.id;

  const selecting = () => {
    const chosen = getSelection();
    return !chosen.isCollapsed && content.contains(chosen.anchorNode);
  };

  function replace(html) {
    const open = new Set([...content.querySelectorAll("details[open]")].map((d) => d.dataset.id));
    const active = document.activeElement;
    const row = active?.tagName === "SUMMARY" ? idOf(active) : undefined;
    const copy = [...content.querySelectorAll(".copy")].indexOf(active);
    const before = headline();
    content.innerHTML = html;
    for (const line of content.querySelectorAll("details")) {
      line.open = open.has(line.dataset.id);
      if (line.dataset.id === row) line.querySelector("summary").focus({ preventScroll: true });
    }
    if (copy >= 0) content.querySelectorAll(".copy")[copy]?.focus({ preventScroll: true });
    if (headline() !== before) said.textContent = headline();
  }

  async function refresh() {
    if (busy) return;
    busy = true;
    clearTimeout(timer);
    try {
      const answer = await fetch("content", {
        cache: "no-store",
        signal: AbortSignal.timeout(PATIENCE_MS),
      });
      if (!answer.ok) throw new Error(answer.status);
      const html = await answer.text();
      // A selection would be lost, so it gets half a minute; old numbers must not stay longer.
      if (selecting() && postponed < KEEP_SELECTION_FOR) {
        postponed += 1;
      } else {
        postponed = 0;
        replace(html);
      }
      failures = 0;
    } catch {
      failures += 1;
    }
    stopped.hidden = failures < 2;
    document.body.classList.toggle("old", failures >= 2);
    busy = false;
    // A stopped StockWise comes back with another address, so asking for ever helps nobody.
    if (!document.hidden && failures < GIVE_UP_AFTER) timer = setTimeout(refresh, EVERY_MS);
  }

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) clearTimeout(timer);
    else refresh();
  });

  content.addEventListener("click", async (event) => {
    const button = event.target.closest(".copy");
    if (!button) return;
    const text = button.previousElementSibling;
    try {
      await navigator.clipboard.writeText(text.textContent);
      button.textContent = "Copied";
    } catch {
      getSelection().selectAllChildren(text);
      button.textContent = "Selected, now copy it";
    }
  });

  document.addEventListener("keydown", (event) => {
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    if (event.key === "r") refresh();
    if (event.key === "?") document.querySelector("footer").scrollIntoView();
    if (event.key !== "j" && event.key !== "k") return;
    const all = rows();
    const at = all.indexOf(document.activeElement) + (event.key === "j" ? 1 : -1);
    all[Math.max(0, Math.min(all.length - 1, at))]?.focus();
  });

  refresh();
})();
