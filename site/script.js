// Theme, menu, copy buttons and the search. Nothing leaves the browser.
const root = document.documentElement;
const up = root.dataset.up;
const $ = (selector) => document.querySelector(selector);
const make = (tag, values) => Object.assign(document.createElement(tag), values);

$(".theme").onclick = () => {
  root.dataset.theme = root.dataset.theme === "light" ? "dark" : "light";
  try { localStorage.setItem("theme", root.dataset.theme); } catch { /* private window */ }
};

const showMenu = (open) => {
  root.classList.toggle("open", open);
  $(".menu").setAttribute("aria-expanded", open);
};
$(".menu").onclick = () => showMenu(!root.classList.contains("open"));
$("nav").onclick = (event) => event.target.closest("a") && showMenu(false);
const active = $("nav [aria-current]");
if (active) $("nav").scrollTop = active.offsetTop - innerHeight / 3;

// The browser gives out the clipboard only over https and on this computer.
if (navigator.clipboard) {
  for (const block of document.querySelectorAll("pre")) {
    const button = make("button", { textContent: "Copy", className: "copy" });
    button.onclick = async () => {
      await navigator.clipboard.writeText(block.querySelector("code").textContent);
      button.textContent = "Copied";
      setTimeout(() => (button.textContent = "Copy"), 1500);
    };
    block.append(button);
  }
}

// The section in view, marked in the list beside the text.
const links = new Map([...document.querySelectorAll("aside.toc a")].map((a) => [a.hash.slice(1), a]));
if (links.size) {
  const heads = [...links.keys()].map((id) => document.getElementById(decodeURIComponent(id)));
  const mark = () => {
    const now = heads.findLast((head) => head.getBoundingClientRect().top < 120) ?? heads[0];
    for (const a of links.values()) a.classList.toggle("now", decodeURIComponent(a.hash.slice(1)) === now.id);
  };
  addEventListener("scroll", mark, { passive: true });
  mark();
}

const dialog = $("dialog");
const input = $("dialog input");
const list = $("dialog ol");
const note = $("dialog p");
const fold = (text) => text.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();
let index;
let loading;
const load = () =>
  loading ??= new Promise((onload, onerror) =>
    document.head.append(make("script", { src: up + "search.js", onload, onerror }))
  ).then(() => {
    index = window.heyaSearch.map((x) => ({ ...x, t: fold(x.title), p: fold(x.page), b: fold(x.text) }));
    show();
  }, () => (note.textContent = "The search did not load. Open the page again."));

/** Every word must occur. Headings count more than text. */
function find(query) {
  const words = fold(query).split(/\s+/).filter(Boolean)
    // "backups" also finds "backup".
    .map((word) => word.length > 4 ? word.replace(/(ing|ed|s)$/, "") : word);
  if (!words.length) return [];
  const found = [];
  for (const x of index) {
    let score = x.url.includes("#") ? 0 : 3;
    const all = words.every((word) => {
      const points = (x.t.includes(word) ? 12 : 0) + (x.p.includes(word) ? 5 : 0) +
        Math.min(4, x.b.split(word).length - 1);
      score += points + (x.t.split(/\W+/).includes(word) ? 6 : 0);
      return points;
    });
    if (all) found.push({ ...x, score, words });
  }
  return found.sort((a, b) => b.score - a.score).slice(0, 12);
}
function excerpt({ text, b, words }) {
  const places = words.map((word) => b.indexOf(word)).filter((n) => n >= 0);
  const at = places.length ? Math.max(0, Math.min(...places) - 50) : 0;
  const start = at ? text.indexOf(" ", at) + 1 : 0;
  return (start ? "… " : "") + text.slice(start, start + 150) + (text.length > start + 150 ? " …" : "");
}
let chosen = 0;
function choose(n) {
  const rows = [...list.children];
  if (!rows.length) return;
  chosen = (n + rows.length) % rows.length;
  rows.forEach((row, i) => row.classList.toggle("now", i === chosen));
  rows[chosen].scrollIntoView({ block: "nearest" });
}
function show() {
  if (!index) return;
  const found = find(input.value);
  list.replaceChildren(...found.map((x) => {
    const a = make("a", { href: up + x.url, onclick: () => dialog.close() });
    a.append(
      make("b", { textContent: x.title }),
      make("small", { textContent: x.title === x.page ? "" : x.page }),
      make("span", { textContent: excerpt(x) }),
    );
    const row = make("li");
    row.append(a);
    return row;
  }));
  note.textContent = input.value.trim() && !found.length
    ? "Nothing found. Try one word, such as “backup”."
    : "";
  choose(0);
}
function search() {
  showMenu(false);
  if (!dialog.open) dialog.showModal();
  input.select();
  load();
}
$(".find").onclick = search;
input.oninput = show;
input.onkeydown = (event) => {
  if (event.key === "ArrowDown") choose(chosen + 1);
  else if (event.key === "ArrowUp") choose(chosen - 1);
  else if (event.key === "Enter") list.children[chosen]?.firstChild.click();
  else return;
  event.preventDefault();
};
dialog.onclick = (event) => event.target === dialog && dialog.close();
addEventListener("keydown", (event) => {
  const typing = event.target.closest?.("input, textarea");
  const k = event.key.toLowerCase() === "k" && (event.metaKey || event.ctrlKey);
  if (k || (event.key === "/" && !typing)) {
    event.preventDefault();
    search();
  } else if (event.key === "Escape") showMenu(false);
});
