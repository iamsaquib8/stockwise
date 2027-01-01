// Refreshes the content, keeps the reader's place, and adds keys. The server writes the words and the numbers.
(() => {
  const EVERY_MS = 5000;
  // While older prices are on their way.
  const SOON_MS = 1000;
  // Longer than the server waits for prices.
  const PATIENCE_MS = 15000;
  const GIVE_UP_AFTER = 5;
  const KEEP_SELECTION_FOR = 6;
  const root = document.documentElement;

  // The browser remembers these two, and StockWise does not. They are set before anything is drawn, so that
  // hidden amounts never show for a moment.
  const remembered = (name) => {
    try {
      return localStorage.getItem(`stockwise-${name}`);
    } catch {
      return null;
    }
  };
  const remember = (name, value) => {
    try {
      localStorage.setItem(`stockwise-${name}`, value);
    } catch {
      // Then it holds for this page.
    }
  };
  const theme = remembered("theme");
  if (theme === "light" || theme === "dark") root.dataset.theme = theme;
  if (remembered("hide") === "yes") root.classList.add("hide");

  const begin = () => {
    const content = document.getElementById("content");
    const stopped = document.getElementById("stopped");
    const said = document.getElementById("said");
    const finder = document.getElementById("finder");
    const keys = document.getElementById("keys");
    let from = content.dataset.from;
    let shown = "";
    let timer = 0;
    let failures = 0;
    let busy = false;
    let again = false;
    let postponed = 0;

    const headline = () => content.querySelector("h1")?.innerText ?? "";
    const rows = () =>
      [...content.querySelectorAll("summary, .shares a, .links a")].filter((s) => s.offsetParent);
    // What had the focus, in words that still fit after the content was replaced.
    const placeOf = (active) => {
      if (!content.contains(active)) return undefined;
      const all = (kind) => [...content.querySelectorAll(kind)];
      if (active.tagName === "SUMMARY") {
        const id = active.closest("details").dataset.id;
        return () => all("details").find((d) => d.dataset.id === id)?.querySelector("summary");
      }
      for (const kind of ["a", ".copy", ".chart"]) {
        const at = all(kind).indexOf(active);
        if (at >= 0) return () => all(kind)[at];
      }
      return undefined;
    };

    const reading = () => {
      const chosen = getSelection();
      const selects = !chosen.isCollapsed && content.contains(chosen.anchorNode);
      return selects || content.querySelector(".tip") !== null;
    };

    function replace(html) {
      const open = new Set([...content.querySelectorAll("details[open]")].map((d) => d.dataset.id));
      const place = placeOf(document.activeElement);
      const scrolled = [...content.querySelectorAll(".scroll")].map((s) => s.scrollLeft);
      const before = headline();
      content.innerHTML = html;
      for (const line of content.querySelectorAll("details")) line.open = open.has(line.dataset.id);
      content.querySelectorAll(".scroll").forEach((s, i) => (s.scrollLeft = scrolled[i] ?? 0));
      place?.()?.focus({ preventScroll: true });
      if (headline() !== before) said.textContent = headline();
    }

    async function refresh() {
      if (busy) {
        again = true;
        return;
      }
      busy = true;
      clearTimeout(timer);
      const asked = from;
      try {
        const answer = await fetch(asked, {
          cache: "no-store",
          signal: AbortSignal.timeout(PATIENCE_MS),
        });
        if (!answer.ok) throw new Error(answer.status);
        const html = await answer.text();
        if (asked !== from) {
          // Another period was chosen meanwhile.
        } else if (reading() && postponed < KEEP_SELECTION_FOR) {
          // It would be lost, so it gets half a minute; old numbers must not stay longer.
          postponed += 1;
        } else if (html !== shown) {
          postponed = 0;
          shown = html;
          replace(html);
        }
        failures = 0;
      } catch {
        failures += 1;
      }
      stopped.hidden = failures < 2;
      document.body.classList.toggle("old", failures >= 2);
      busy = false;
      if (again) {
        again = false;
        refresh();
        return;
      }
      const wait = content.querySelector("[data-waiting]") ? SOON_MS : EVERY_MS;
      // A stopped StockWise comes back with another address, so asking for ever helps nobody.
      if (!document.hidden && failures < GIVE_UP_AFTER) timer = setTimeout(refresh, wait);
    }

    document.addEventListener("visibilitychange", () => {
      if (document.hidden) clearTimeout(timer);
      else refresh();
    });

    content.addEventListener("click", async (event) => {
      const way = event.target.closest("a.stay");
      if (way && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
        // Another period or rule of the same share: only the content changes.
        event.preventDefault();
        const address = way.getAttribute("href");
        history.replaceState(null, "", address);
        from = `content/${address}`;
        // At once, so that the next key starts from here.
        for (const other of way.parentElement.children) other.removeAttribute("aria-current");
        way.setAttribute("aria-current", "true");
        unread();
        refresh();
        return;
      }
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

    // Reading the chart: a line follows the pointer or the arrow keys, and names the row of the table below.
    const pointsOf = (chart) => [...chart.parentElement.querySelectorAll(".points tbody tr")].reverse();
    const unread = () => {
      for (const sign of content.querySelectorAll(".tip, .hair")) sign.remove();
    };
    function read(chart, at) {
      const points = pointsOf(chart);
      if (points.length === 0) return;
      const row = points[Math.max(0, Math.min(points.length - 1, at))];
      chart.dataset.at = points.indexOf(row);
      const plot = chart.querySelector(".plot").getBoundingClientRect();
      const left = plot.left - chart.getBoundingClientRect().left;
      const x = left + (plot.width * Number(row.dataset.x)) / 100;
      unread();
      const hair = document.createElement("div");
      hair.className = "hair";
      hair.style.left = `${x}px`;
      const tip = document.createElement("div");
      tip.className = "tip";
      const [day, close, average, happened] = row.cells;
      const line = (cell, before) => {
        if (!cell.textContent) return;
        const text = document.createElement("div");
        text.append(before, ...[...cell.childNodes].map((node) => node.cloneNode(true)));
        tip.append(text);
      };
      line(day, "");
      line(close, "Close ");
      line(average, "200-day average ");
      line(happened, "");
      chart.append(hair, tip);
      const width = tip.offsetWidth;
      tip.style.left = `${x + 12 + width > chart.clientWidth ? Math.max(0, x - width - 12) : x + 12}px`;
      return tip;
    }
    content.addEventListener("pointermove", (event) => {
      const chart = event.target.closest(".chart");
      if (!chart) return;
      const plot = chart.querySelector(".plot").getBoundingClientRect();
      const x = ((event.clientX - plot.left) / plot.width) * 100;
      const far = pointsOf(chart).map((row) => Math.abs(Number(row.dataset.x) - x));
      read(chart, far.indexOf(Math.min(...far)));
    });
    content.addEventListener("pointerout", (event) => {
      if (!event.relatedTarget?.closest?.(".chart")) unread();
    });
    content.addEventListener("focusout", unread);
    content.addEventListener("keydown", (event) => {
      const step = { ArrowLeft: -1, ArrowRight: 1, PageUp: -20, PageDown: 20, Home: -1e9, End: 1e9 }[event.key];
      if (!step || !event.target.classList.contains("chart")) return;
      event.preventDefault();
      const at = Number(event.target.dataset.at ?? pointsOf(event.target).length);
      said.textContent = read(event.target, at + step)?.innerText ?? "";
    });

    // The buttons of the top line.
    const hide = document.getElementById("hide");
    const switchHidden = () => {
      const on = root.classList.toggle("hide");
      remember("hide", on ? "yes" : "no");
      hide.setAttribute("aria-pressed", on);
      said.textContent = on ? "Your amounts are hidden" : "Your amounts are shown";
    };
    const switchTheme = () => {
      const now = root.dataset.theme ?? (matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light");
      root.dataset.theme = now === "dark" ? "light" : "dark";
      remember("theme", root.dataset.theme);
    };
    hide.setAttribute("aria-pressed", root.classList.contains("hide"));
    hide.addEventListener("click", switchHidden);
    document.getElementById("theme").addEventListener("click", switchTheme);
    document.getElementById("help").addEventListener("click", () => keys.showModal());
    keys.querySelector("button").addEventListener("click", () => keys.close());
    document.querySelector(".tools").hidden = false;

    const field = finder.querySelector("input");
    const fits = () => [...finder.querySelectorAll("li")].filter((line) => !line.hidden);
    const choose = (line) => {
      for (const each of finder.querySelectorAll("li")) each.classList.toggle("chosen", each === line);
      line?.scrollIntoView({ block: "nearest" });
    };
    const look = () => {
      const text = field.value.trim().toLowerCase();
      for (const line of finder.querySelectorAll("li")) {
        line.hidden = !line.textContent.toLowerCase().includes(text);
      }
      finder.querySelector("p").hidden = fits().length > 0;
      choose(fits()[0]);
    };
    const find = () => {
      field.value = "";
      look();
      finder.showModal();
    };
    document.getElementById("find").addEventListener("click", find);
    field.addEventListener("input", look);
    field.addEventListener("keydown", (event) => {
      const all = fits();
      const at = all.findIndex((line) => line.classList.contains("chosen"));
      if (event.key === "Enter") {
        event.preventDefault();
        all[at]?.querySelector("a").click();
      } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
        event.preventDefault();
        choose(all[Math.max(0, Math.min(all.length - 1, at + (event.key === "ArrowDown" ? 1 : -1)))]);
      }
    });

    document.addEventListener("keydown", (event) => {
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      if (document.querySelector("dialog[open]") || /^(INPUT|SELECT|TEXTAREA)$/.test(event.target.tagName)) return;
      const view = document.querySelector(`nav [data-key="${CSS.escape(event.key)}"]`);
      if (view) view.click();
      if (event.key === "r") refresh();
      if (event.key === "h") switchHidden();
      if (event.key === "t") switchTheme();
      if (event.key === "?") keys.showModal();
      if (event.key === "/") {
        event.preventDefault();
        find();
      }
      if (event.key === "Escape") content.querySelector(".back a")?.click();
      if (event.key === "[" || event.key === "]") {
        const all = [...content.querySelectorAll(".pick a")];
        const at = all.findIndex((a) => a.hasAttribute("aria-current"));
        all[at + (event.key === "]" ? 1 : -1)]?.click();
      }
      if (event.key !== "j" && event.key !== "k") return;
      const all = rows();
      const at = all.indexOf(document.activeElement) + (event.key === "j" ? 1 : -1);
      all[Math.max(0, Math.min(all.length - 1, at))]?.focus();
    });

    refresh();
  };
  document.addEventListener("DOMContentLoaded", begin);
})();
