// Chains & Coins: install, follow, pause and remove chains by hand (arcaded chains.* API).
(() => {
  const MODES = [
    ["full", "Full", "Blocks, coins, and your chosen indexes. Serves the mesh.", true],
    ["shared", "Shared", "Coins, plus your share of the blocks, ord records and token ticks; the rest is held by other arcades and fetched when needed.", true],
    ["chain", "Blockchain only", "Blocks and coins (and Addresses, if you tick it). No protocol indexes.", true],
    ["index", "Index only", "Coming: chosen indexes, blocks borrowed from the mesh.", false],
    ["light", "Light", "Headers only, about 70 MB: no blocks, coins or indexes. Lets this arcade check ARCADE fraud proofs about Bitcoin.", true],
  ];
  // Every index is opt-in. Names, maps and tokens ride on the ord index (ticking one ticks ord);
  // collections needs ord too but is read from it afterwards.
  const INDEXES = [
    ["addresses", "Addresses", "every address's history and balance, and where each coin went (address pages, balances); built after catching up", true],
    ["ledger", "Arcade ledger", "arcade tokens, exchange, arcade NFTs, @tags", true],
    ["profiles", "Profiles", "published keys, names and linked wallets", true],
    ["ord", "Ord index", "inscriptions (Pepinals, Doginals, ...), content served from the chain", true, "ord"],
    ["names", "Names", ".pepe / .doge names and \"p\":\"dns\" claims (needs ord)", true, "ord"],
    ["maps", "Maps", "block maps: <block>.pepemap, .dogemap, .bitmap (needs ord)", true, "ord"],
    ["tokens", "Tokens", "PRC-20 on Pepecoin, DRC-20 on Dogecoin: deploys, mints, transfers, balances (needs ord)", true, "ord"],
    ["collections", "Collections", "NFT collections published on the chain, and Sub 1K (needs ord; read from it, no rebuild)", true, "ord"],
    ["dogefeed", "DogeFeed", "D:// social posts, comments, quotes, likes, follows and tips (DogeFeed and arcades as registrars); serves the D:// indexer API", true, "dogefeed"],
    ["runes", "Runes", "coming: Bitcoin's fungible tokens", false, "runes"],
    ["dunes", "Dunes", "coming: Dogecoin's runes-style tokens", false, "dunes"],
  ];
  const RIDERS = ["names", "maps", "tokens"];
  // Indexes that need ord: ticking one ticks ord, unticking ord unticks them.
  const NEEDS_ORD = [...RIDERS, "collections"];
  let chains = [], open = null, mode = "full", watching = null, poll = null, showHidden = false;

  const msg = (text, bad) => say("c-msg", text, bad);

  // ---------- borrowed coins (borrow.* API) ----------
  const coinAmt = (sat, key) => `${coinNum(Number(sat || 0))} ${TICKERS[key] || key}`;
  const logoOf = (key, name) => coinLogo(key, name, "div", "logo");
  const bmsg = (text, bad) => say("c-bmsg", text, bad);
  async function setBorrow(args, what) {
    try { await api("borrow.set", args); bmsg(what); refresh(); } catch (e) { bmsg(e.message, true); }
  }
  // One row per coin: what it is here (installed, borrowed, neither), its balance, the borrow
  // switch, and Install… or Manage….
  function coinRow(c, bc, globalOn) {
    bc = bc || {};
    const borrowed = !!bc.borrowed;
    const el = document.createElement("div");
    el.className = "brow" + (c.installed || borrowed ? "" : " off");
    const info = document.createElement("div"); info.className = "bi";
    const nm = document.createElement("div"); nm.className = "bn"; nm.textContent = `${c.name} `;
    // Kept here: every block is checked on this arcade, green with no count.
    if (c.installed) nm.prepend(trustDot("green", `${c.name} is kept on this arcade: every block is checked here.`, null, true));
    else if (borrowed && bc.trust) nm.prepend(trustDot(bc.trust, bc.trust_note, bc.trust_hosts));
    // Borrowing on but nobody lends it: grey, 0.
    else if (!c.installed && !borrowed && bc.on !== false && globalOn && !bc.lendable) nm.prepend(trustDot("grey", `No arcade lends ${c.name} right now.`, 0));
    const tk = document.createElement("span"); tk.className = "bt"; tk.textContent = TICKERS[c.key] || c.key; nm.append(tk);
    const d = document.createElement("div"); d.className = "bd";
    const l = document.createElement("div"); l.className = "bl";
    info.append(nm, d);
    // Every chain the same row (Martin 2026-11-20: "all coins and chains should be treated identically"): the home
    // chain and the ARCADE chain are no longer worded or laid out apart.
    if (c.installed) {
      const pct = c.arcade ? (c.overall == null ? 100 : Math.floor(c.overall)) : Math.floor(c.overall || 0);
      const st = String(c.state || (pct >= 100 ? "synced" : "syncing")).split(" [")[0];
      d.textContent = `Installed · ${pct}% · ${st} · ${c.mode || "full"} · block ${(c.tip || 0).toLocaleString()}`;
      if (pct < 100) { const bar = document.createElement("div"); bar.className = "bar"; const i = document.createElement("i"); i.style.width = pct + "%"; bar.append(i); info.append(bar); }
      if (borrowed) {
        const nl = (bc.lenders || []).length;
        l.textContent = `Until it catches up, the borrowed copy answers balances and sends (${nl} lender${nl === 1 ? "" : "s"}, ${String(bc.state || "").replace(/^Borrowed · /, "")}).`;
        info.append(l);
      }
    } else if (borrowed) {
      d.textContent = `${bc.state || "Borrowed"} · from block ${(bc.floor ?? 0).toLocaleString()} · ${bc.coins || 0} coin${bc.coins === 1 ? "" : "s"}${bc.scan ? " · " + bc.scan : ""}`;
      l.textContent = (bc.lenders || []).length ? "Lenders: " + bc.lenders.map((x) => `${x.addr} (tip ${(x.tip || 0).toLocaleString()}${x.disagreed ? ", named another block: not used" : x.behind ? ", stopped far behind: not used until it catches up" : ""}${x.fails ? `, ${x.fails} recent failure${x.fails === 1 ? "" : "s"}` : ""})`).join(" · ") : "No lender right now";
      info.append(l);
    } else {
      d.textContent = "Not installed" + (bc.on === false || !globalOn ? " · borrowing off" : bc.lendable ? " · borrowing starts soon" : " · no arcade lends it right now");
    }
    if (c.arcade && c.local) d.textContent += " · local test chain";
    // Red only: what the problem is (other levels say it in the dot's tooltip).
    if (borrowed && bc.trust === "red" && bc.trust_note) { const w = document.createElement("div"); w.className = "bw"; w.textContent = bc.trust_note; info.append(w); }
    else if (bc.mismatch) { const w = document.createElement("div"); w.className = "bw"; w.textContent = bc.mismatch; info.append(w); }
    const bal = document.createElement("div"); bal.className = "bb"; bal.textContent = borrowed ? coinAmt(bc.balance, c.key) : "";
    const act = document.createElement("div"); act.className = "ba";
    if (!c.installed && bc.key) {
      const sw = document.createElement("label"); sw.className = "sw";
      const cb = document.createElement("input"); cb.type = "checkbox"; cb.checked = !!bc.on; cb.disabled = !globalOn;
      cb.onchange = () => {
        // The home chain not installed here: borrowing is all this arcade has of it (balances, the test coin, @handles).
        if (!cb.checked && c.home && !confirm(`${c.name} isn't installed here, and borrowing it is how this arcade reads your balances, gets its test coin and claims @handles. Stop borrowing it anyway?`)) { cb.checked = true; return; }
        setBorrow({ chain: c.key, on: cb.checked }, cb.checked ? `Borrowing ${c.name}.` : `Stopped borrowing ${c.name}; its borrowed data is removed.`);
      };
      sw.append(cb, document.createTextNode(" Borrow"));
      act.append(sw);
    }
    // The sync queue: one chain at a time, in order (chains.queue_first, chains.start_now).
    if (c.queued) act.append(...queueButtons(c));
    // Paused by chains.start_now: it continues at its turn.
    if (c.installed && c.queued_resume) d.textContent += ` · continues #${c.queued} in the queue`;
    // A chain still syncing (the one being installed now), and one paused by hand: the Manage panel's Pause / Resume.
    const syncing = c.installing || (c.state !== "paused" && Math.floor(c.overall || 0) < 100);
    if (c.installed && !c.home && !c.arcade && ((syncing && c.state !== "paused") || (c.state === "paused" && !c.queued_resume))) {
      const paused = c.state === "paused";
      act.append(smallBtn(paused ? "Resume" : "Pause", paused ? `Resume syncing ${c.name}.` : `Pause ${c.name}: the next chain in the queue starts. Resume it here or from Manage….`,
        () => pauseChain(c.key, !paused).then(() => msg(paused ? `${c.name} resumes.` : `${c.name} is paused; it stays paused until you resume it.`))));
    }
    const btn = document.createElement("button");
    if (c.installed) { btn.textContent = "Manage…"; btn.onclick = () => { manage(c.key); reveal(); }; }
    else if (c.queued) {
      // One install at a time: this one waits its turn.
      btn.textContent = `Queued #${c.queued} · Cancel`;
      btn.onclick = async () => { try { await api("chains.unqueue", { key: c.key }); msg(`${c.name} is out of the install queue.`); refresh(); } catch (e) { msg(e.message, true); } };
    }
    else { btn.textContent = "Install…"; btn.className = "primary"; btn.onclick = () => { choose(c); reveal(); }; }
    act.append(btn);
    // Hide / Unhide (chains.hide): display only, for every chain alike.
    {
      const hb = document.createElement("button"); hb.className = "linkish";
      hb.textContent = c.hidden ? "Unhide" : "Hide";
      hb.title = c.hidden ? `Show ${c.name} in the list again.` : `Hide ${c.name} from this list. Hiding only hides it: an installed chain keeps running, and nothing is removed or paused. "Show hidden chains" below brings it back.`;
      hb.setAttribute("aria-label", `${c.hidden ? "Unhide" : "Hide"} ${c.name}`);
      hb.onclick = async () => { try { await api("chains.hide", { key: c.key, hidden: !c.hidden }); msg(""); refresh(); } catch (e) { bmsg(e.message, true); } };
      act.append(hb);
    }
    if (c.hidden) el.classList.add("hid");
    el.append(logoOf(c.key, c.name), info, bal, act);
    return el;
  }
  function smallBtn(text, title, fn) {
    const b = document.createElement("button"); b.className = "small"; b.textContent = text; b.title = title;
    b.onclick = async () => { b.disabled = true; try { await fn(); refresh(); } catch (e) { b.disabled = false; bmsg(e.message, true); } };
    return b;
  }
  // The Manage panel's Pause / Resume (chains.pause, chains.resume): by hand, so the queue never resumes it.
  const pauseChain = (key, pause) => api(pause ? "chains.pause" : "chains.resume", { key });
  // A queued row's Sync next (to the front of the queue) and Sync now (the chain installing now is
  // paused and continues right after it).
  function queueButtons(c) {
    const out = [];
    if (c.queued > 1) out.push(smallBtn("Sync next", `Move ${c.name} to the front of the queue: it starts when the chain syncing now has caught up.`, async () => {
      await api("chains.queue_first", { key: c.key }); bmsg(`${c.name} is next in the queue.`, false);
    }));
    out.push(smallBtn("Sync now", `Start ${c.name} now. The chain syncing now is paused and continues right after it. Not while ${HOME.name} or the ARCADE chain is catching up.`, async () => {
      const r = await api("chains.start_now", { key: c.key });
      const p = (r.paused || []).map((k) => (chains.find((x) => x.key === k) || {}).name || k);
      bmsg(`${c.name} starts now${p.length ? `; ${p.join(", ")} paused and continues after it` : ""}.`, false);
    }));
    return out;
  }
  $("c-show-hidden").onclick = () => { showHidden = !showHidden; refresh(); };
  $("c-borrow-on").onchange = () => setBorrow({ on: $("c-borrow-on").checked }, $("c-borrow-on").checked ? "Borrowing every coin other arcades lend." : "Borrowing is off; borrowed data is removed.");

  async function refresh() {
    try { chains = await api("chains.list"); } catch (e) { return; }
    let b = { on: false, chains: [] };
    try { b = await api("borrow.status"); } catch (e) { /* borrowing unavailable: rows still show */ }
    $("c-borrow-on").checked = !!b.on;
    const by = Object.fromEntries((b.chains || []).map((x) => [x.key, x]));
    // Hidden chains (chains.hide) are left out unless "Show hidden chains" is on.
    const nHidden = chains.filter((c) => c.hidden).length;
    if (!nHidden) showHidden = false;
    $("c-show-hidden").hidden = !nHidden;
    $("c-show-hidden").textContent = showHidden ? `Leave hidden chains out (${nHidden})` : `Show hidden chains (${nHidden})`;
    $("c-list").replaceChildren(...chains.filter((c) => showHidden || !c.hidden).map((c) => coinRow(c, by[c.key], b.on)));
    if (watching) {
      try { showProgress(await api("chains.status", { key: watching })); } catch (e) { msg(e.message, true); }
    }
  }

  // Sizes as other arcades report them (median; this arcade counts too when it has the chain).
  const size = (b) => b == null ? null : b >= 1e12 ? (b / 1e12).toFixed(2) + " TB" : b >= 1e9 ? (b / 1e9).toFixed(1) + " GB" : b >= 1e6 ? Math.max(1, Math.round(b / 1e6)) + " MB" : "under 1 MB";
  const who = (n) => n === 1 ? "1 arcade" : `${n} arcades`;
  function modeSize(c, k) {
    if (k === "light") return c.key === "btc" ? "About 70 MB" : "";
    const z = c.sizes || {};
    const b = z.modes?.[k];
    if (b == null) return "Size: no arcade has reported this chain yet.";
    const at = z.height ? ` at block ${z.height.toLocaleString()}` : "";
    const shareNote = k === "shared" ? ` · ${z.sharing} arcade${z.sharing === 1 ? "" : "s"} would share it, each block range kept by ${z.copies}` : "";
    return `About ${size(b)}${k === "full" || k === "index" || k === "shared" ? " plus the indexes you pick" : ""} · reported by ${who(z.reports)}${at}${shareNote}`;
  }
  function ixSize(c, k) {
    const x = c.sizes?.indexes?.[k];
    if (!x) return "size not reported yet";
    const b = mode === "shared" && x.shared_bytes != null ? x.shared_bytes : x.bytes;
    return `+ ${size(b)}${mode === "shared" && b !== x.bytes ? " (your share)" : ""} · ${who(x.reports)}`;
  }
  function total(c) {
    const base = c.sizes?.modes?.[mode];
    if (base == null) return "";
    let sum = base, unknown = [];
    for (const i of $("c-idx").querySelectorAll("input:checked")) {
      const x = c.sizes?.indexes?.[i.dataset.k];
      if (x) sum += mode === "shared" && x.shared_bytes != null ? x.shared_bytes : x.bytes; else unknown.push(i.dataset.k);
    }
    return `This install: about ${size(sum)}${unknown.length ? ` plus ${unknown.join(", ")} (not reported yet)` : ""}. Chains grow, so leave room.`;
  }

  function choose(c) {
    open = c; watching = null;
    $("c-installer").hidden = false; $("c-choose").hidden = false; $("c-progress").hidden = true; msg("");
    $("c-title").textContent = `Install ${c.name}`;
    driveChoice(c);
    coreChoice(c);
    // The ARCADE chain is kept whole and comes over the mesh: nothing to choose.
    for (const id of ["c-modes", "c-idx"]) { $(id).hidden = !!c.arcade; $(id).previousElementSibling.hidden = !!c.arcade; }
    if (c.arcade) {
      $("c-modes").replaceChildren(); $("c-idx").replaceChildren();
      $("c-from").textContent = "From the arcades this one is linked to: ARCADE blocks travel over the arcade mesh itself.";
      $("c-est").textContent = "The whole chain is kept: its blocks and coins, with every address's history. Removing it later deletes its blocks from this arcade; coins stay on the chain and your wallet keeps its keys.";
      $("c-total").hidden = true;
      return;
    }
    // Light (headers only) is offered for Bitcoin alone, by choice: nothing adds it by itself.
    const lightOk = c.key === "btc";
    if (mode === "light" && !lightOk) mode = "full";
    $("c-modes").replaceChildren(...MODES.map(([k, t, d, ok0]) => {
      const ok = ok0 && (k !== "light" || lightOk);
      if (k === "light" && !lightOk) d = "Bitcoin only: headers only.";
      const l = document.createElement("label");
      l.className = "mode" + (k === mode ? " sel" : "") + (ok ? "" : " off");
      l.innerHTML = `<input type="radio" name="mode" ${k === mode ? "checked" : ""} ${ok ? "" : "disabled"}><b></b><small></small><small class="sz"></small>`;
      l.querySelector("b").textContent = t; l.querySelector("small").textContent = d;
      l.querySelector(".sz").textContent = modeSize(c, k);
      if (ok) l.onclick = () => { mode = k; choose(c); };
      return l;
    }));
    const noIdx = mode === "chain", light = mode === "light";
    // Runes only on Bitcoin, dunes only on Dogecoin: other chains don't list them.
    $("c-idx").replaceChildren(...INDEXES.filter(([, , , , needs]) => (needs !== "runes" || c.runes) && (needs !== "dunes" || c.dunes) && (needs !== "dogefeed" || c.dogefeed)).map(([k, t, d, ok, needs]) => {
      const can = ok && !light && (!noIdx || k === "addresses") && (needs !== "ord" || c.ord) && (k !== "tokens" || c.tokens);
      const l = document.createElement("label");
      l.className = can ? "" : "off";
      l.innerHTML = `<input type="checkbox" data-k="${k}" ${can ? "" : "disabled"}> <b></b> <small></small> <small class="sz"></small>`;
      if (can) l.querySelector(".sz").textContent = ixSize(c, k);
      l.querySelector("b").textContent = k === "tokens" && c.tokens ? `${c.tokens} tokens` : t;
      l.querySelector("small").textContent = can || !ok ? d : k === "tokens" && c.ord ? "no token protocol known on this chain yet" : "not available on this chain yet";
      const box = l.querySelector("input");
      box.onchange = () => {
        const all = $("c-idx");
        if (box.checked && NEEDS_ORD.includes(k)) all.querySelector('input[data-k="ord"]').checked = true;
        if (!box.checked && k === "ord") NEEDS_ORD.forEach((r) => { const x = all.querySelector(`input[data-k="${r}"]`); if (x) x.checked = false; });
        $("c-total").textContent = total(c);
        $("c-total").hidden = !$("c-total").textContent;
      };
      return l;
    }));
    $("c-est").textContent = light ? "Bitcoin's headers only (about 70 MB, a few minutes): no blocks, coins or indexes. Remove it any time." : noIdx ? "Blocks and coins; Addresses if you tick it, no protocol indexes." : "Nothing is ticked for you: choose the indexes you want. Each can be removed later. Addresses are built in one sorted pass after the chain catches up, which is much faster.";
    $("c-total").textContent = total(c);
    $("c-total").hidden = !$("c-total").textContent;
    const offers = c.offers || 0;
    $("c-from").textContent = offers
      ? `From the arcade mesh first: ${offers} arcade${offers === 1 ? "" : "s"} offer ${c.name} right now. Then the coin's own P2P network for anything left.`
      : `Arcades on the mesh are asked first (this waits up to a minute and a half for their answers), then the coin's own P2P network.`;
  }

  // An operator who already runs the coin's Core reads its folder in place (chains.add core_dir);
  // everyone else gets the default: an init install where the chain allows it.
  let useCore = false, coreKey = null;
  function coreChoice(c) {
    const own = !c.arcade && !c.home;
    $("c-core").hidden = !own;
    if (coreKey !== c.key) { coreKey = c.key; useCore = false; $("c-core-dir").value = ""; }
    if (!own) { useCore = false; return; }
    $("c-core-q").textContent = `Do you already run ${c.name} Core on this computer?`;
    $("c-core-no").textContent = c.init_install
      ? "Download it: headers first, then the blocks from many sources at once, built in bulk."
      : "Download it from the mesh and the coin's own network.";
    const pick = (yes) => {
      useCore = yes;
      for (const l of $("c-core-pick").querySelectorAll("label")) {
        const on = (l.querySelector("input").value === "yes") === yes;
        l.classList.toggle("sel", on); l.querySelector("input").checked = on;
      }
      $("c-core-dir").hidden = !yes;
      if (yes) $("c-core-dir").focus();
    };
    for (const l of $("c-core-pick").querySelectorAll("label")) l.onclick = () => pick(l.querySelector("input").value === "yes");
    pick(useCore);
  }

  // Which drive a chain's file goes on (chains.drives): this arcade's own by default, or another
  // mounted disk. Installed chains can move later (driveBox).
  let drive = "home", drivesAt = 0, drivesList = [];
  async function loadDrives() {
    if (Date.now() - drivesAt > 30000) { try { drivesList = await api("chains.drives"); drivesAt = Date.now(); } catch { drivesList = []; } }
    return drivesList;
  }
  const driveText = (d) => `${d.home ? "This arcade's drive" : d.label} · ${gb(d.free)} free of ${gb(d.size)}`;
  async function driveChoice(c) {
    const box = $("c-drive");
    box.hidden = !!c.arcade; box.previousElementSibling.hidden = !!c.arcade;
    if (c.arcade) return;
    const list = await loadDrives();
    if (!list.some((d) => d.id === drive)) drive = "home";
    box.replaceChildren(...list.map((d) => {
      const l = document.createElement("label");
      l.className = "mode" + (d.id === drive ? " sel" : "") + (d.ok ? "" : " off");
      l.innerHTML = `<input type="radio" name="drive" ${d.id === drive ? "checked" : ""} ${d.ok ? "" : "disabled"}><b></b><small></small>`;
      l.querySelector("b").textContent = driveText(d);
      l.querySelector("small").textContent = d.ok ? `Kept in ${d.path}` : `The arcade can't write here yet. In a terminal: ${d.fix}`;
      if (d.ok) l.onclick = () => { drive = d.id; driveChoice(c); };
      return l;
    }));
  }

  // An installed chain: which drive its file is on, and moving it to another one.
  async function driveBox(st) {
    let box = document.getElementById("c-place");
    if (!box) { box = document.createElement("div"); box.id = "c-place"; box.className = "addix"; $("c-stages").before(box); }
    if (!st.place || st.home || st.arcade) { box.replaceChildren(); return; }
    // Not while the operator is picking a drive (the panel refreshes every few seconds).
    if (box.contains(document.activeElement) && !(st.move && !st.move.finished)) return;
    const row = document.createElement("div"); row.className = "addrow";
    const t = document.createElement("div"); t.innerHTML = "<b></b><small></small>";
    const mv = st.move;
    const on = st.place.drive === "home" ? "this arcade's drive" : st.place.drive || "another drive";
    if (mv && !mv.finished) {
      t.querySelector("b").textContent = `Moving to ${mv.to} · ${mv.phase === "stopping" ? "stopping its sync" : `${gb(mv.bytes_done)} of ${gb(mv.bytes)} (${mv.pct.toFixed(0)}%)`}`;
      t.querySelector("small").textContent = "Its sync waits while the file is copied, then goes on from the new drive. The old copy is deleted once the new one is in use.";
      row.append(t); box.replaceChildren(row); return;
    }
    t.querySelector("b").textContent = `Stored on ${on} · ${gb(st.place.bytes)}`;
    t.querySelector("small").textContent = (mv && mv.error ? `Last move failed: ${mv.error}. ` : "") + `${st.place.dir} · ${gb(st.place.free)} free there`;
    row.append(t);
    const list = (await loadDrives()).filter((d) => d.ok && d.id !== st.place.drive);
    if (list.length) {
      const sel = document.createElement("select");
      sel.append(...list.map((d) => Object.assign(document.createElement("option"), { value: d.id, textContent: driveText(d) })));
      const b = document.createElement("button"); b.className = "small"; b.textContent = "Move";
      b.onclick = async () => {
        const d = list.find((x) => x.id === sel.value);
        if (!confirm(`Move ${st.name} (${gb(st.place.bytes)}) to ${d.home ? "this arcade's drive" : d.label}? Its sync pauses while the file is copied.`)) return;
        b.disabled = true;
        try { await api("chains.move", { key: st.key, drive: sel.value }); msg(`Moving ${st.name}…`); refresh(); } catch (e) { b.disabled = false; msg(e.message, true); }
      };
      const ctl = document.createElement("div"); ctl.append(sel, " ", b); row.append(ctl);
    }
    box.replaceChildren(row);
  }

  // Bring the install card into view (it sits below the list of coins).
  function reveal() {
    const el = $("c-installer");
    requestAnimationFrame(() => el.scrollIntoView({ behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth", block: "start" }));
  }

  async function install() {
    const withIdx = [...$("c-idx").querySelectorAll("input:checked")].map((i) => i.dataset.k);
    try {
      const req = open.arcade ? { key: open.key } : { key: open.key, mode, with: withIdx, drive };
      if (!open.arcade && !open.home && useCore) {
        const dir = $("c-core-dir").value.trim();
        if (!dir) { msg(`Give the folder of your ${open.name} Core, or pick No.`, true); $("c-core-dir").focus(); return; }
        if (!["full", "chain"].includes(mode)) { msg("Reading your Core's folder needs every block kept: pick Full or Chain storage.", true); return; }
        req.core_dir = dir;
      }
      const st = await api("chains.add", req);
      if (st.queued) {
        // Another chain is still being installed, or others wait: this one starts by itself at its turn (smallest first).
        $("c-installer").hidden = true;
        msg(st.behind
          ? `${open.name} waits its turn (#${st.position} in the queue); it installs by itself once ${st.behind.toUpperCase()} has caught up. One install runs at a time, smallest first.`
          : `${open.name} is #${st.position} in the queue; it installs by itself at its turn. One install runs at a time, smallest first.`);
        refresh();
        return;
      }
      watching = open.key; showProgress(st); refresh();
    } catch (e) { msg(e.message, true); }
  }

  async function manage(key) {
    watching = key; $("c-installer").hidden = false; $("c-choose").hidden = true; msg("");
    try { showProgress(await api("chains.status", { key })); } catch (e) { msg(e.message, true); }
  }

  // A Core-data copy (chains.copy_*): offered far behind, fetched only when the operator picks it.
  const gb = (b) => `${(Number(b || 0) / 1e9).toFixed(b >= 1e10 ? 0 : 1)} GB`;
  function copyBox(st) {
    let box = document.getElementById("c-copy");
    if (!box) { box = document.createElement("div"); box.id = "c-copy"; box.className = "addix"; $("c-stages").before(box); }
    const cp = st.copy || {};
    const parts = [];
    const btn = (text, cls, fn) => { const b = document.createElement("button"); b.textContent = text; if (cls) b.className = cls; b.onclick = async () => { b.disabled = true; try { await fn(); refresh(); } catch (e) { b.disabled = false; msg(e.message, true); } }; return b; };
    const maker = (m) => `arcade ${(m || "").slice(0, 8)}`;
    if (cp.job) {
      const row = document.createElement("div"); row.className = "addrow";
      const t = document.createElement("div"); t.innerHTML = "<b></b><small></small>";
      t.querySelector("b").textContent = cp.job.phase === "failed" ? "Bootstrap from a copy failed" : `Bootstrapping from a copy made by ${maker(cp.job.maker)} at block ${Number(cp.job.height).toLocaleString()}`;
      t.querySelector("small").textContent = cp.job.phase === "failed" ? cp.job.detail : `${cp.job.pieces_done} of ${cp.job.pieces} pieces · ${gb(cp.job.bytes_done)} of ${gb(cp.job.bytes)} · ${cp.job.mb_s} MB/s · ${cp.job.holders} holder(s)${cp.job.prep ? " · " + cp.job.prep : ""}`;
      row.append(t);
      if (cp.job.phase !== "coins") row.append(btn(cp.job.phase === "failed" ? "Dismiss" : "Cancel and sync it myself", "small", () => api("chains.copy_cancel", { key: st.key })));
      parts.push(row);
    } else if (cp.offer && cp.worth && !cp.declined) {
      const row = document.createElement("div"); row.className = "addrow";
      const t = document.createElement("div"); t.innerHTML = "<b></b><small></small><label class=\"small\"><input type=\"checkbox\"> fetch its blocks too (instead of from the network)</label>";
      t.querySelector("b").textContent = `Bootstrap from a copy (≈ ${gb(cp.offer.bytes)} in all, from ${maker(cp.offer.maker)})`;
      t.querySelector("small").textContent = `${(cp.behind || 0).toLocaleString()} blocks behind. A Core node's coin set at block ${Number(cp.offer.height).toLocaleString()}, offered by ${cp.offer.holders} linked arcade(s): only its coin set is fetched (the blocks this arcade lacks come from the network and are stored without replaying them). The tip is checked against this arcade's own headers; the coin set is trusted from its maker until it is re-checked from the blocks.`;
      const all = t.querySelector("input");
      const go = document.createElement("div"); go.className = "row";
      go.append(btn("Bootstrap from a copy", "primary", () => api("chains.copy_start", { key: st.key, what: all.checked ? "all" : "coins" })),
        btn("Sync it myself instead", "", () => api("chains.copy_cancel", { key: st.key })));
      row.append(t, go);
      parts.push(row);
    }
    if (cp.trusted) {
      const n = document.createElement("p"); n.className = "small";
      n.textContent = `Trusted coin set: taken from a copy made by ${maker(cp.trusted.maker)} at block ${Number(cp.trusted.height).toLocaleString()}; it is being re-checked from the blocks.`;
      parts.push(n);
    } else if (cp.verified && cp.verified.replaced) {
      const n = document.createElement("p"); n.className = "small";
      n.textContent = `The copy's coin set from ${maker(cp.verified.maker)} did not match the blocks; this arcade's own replaced it at block ${Number(cp.verified.height).toLocaleString()}.`;
      parts.push(n);
    }
    box.replaceChildren(...parts);
    box.hidden = parts.length === 0;
  }

  // Earn ARCADE (docs/ARCADECHAIN.md §14.17): one switch per coin. On, the coin's whole
  // database is sealed from block 0 to the tip, then each new block as it settles; the sealed
  // copy is the only copy and earns ARCADE. One line says where it stands.
  const fmtN = (n) => Number(n || 0).toLocaleString();
  const mib = (b) => `${(Number(b || 0) / 1048576).toFixed(b >= 1073741824 ? 0 : 1)} MiB`;
  async function earnBox(st) {
    let box = document.getElementById("c-earn");
    if (!box) { box = document.createElement("div"); box.id = "c-earn"; box.className = "earn"; $("c-stages").after(box); }
    if (st.arcade) { box.hidden = true; return; }
    box.hidden = false;
    let e;
    try { e = await api("arc.earn", { chain: st.key }); } catch (err) { box.hidden = true; return; }
    const full = st.mode === "full";
    // A coin the ARCADE chain doesn't list can't earn: no switch that reads on (docs/EARN.md).
    const paid = e.paid !== false;
    const sw = document.createElement("label"); sw.className = "switch";
    const cb = document.createElement("input"); cb.type = "checkbox"; cb.checked = !!e.on && paid; cb.disabled = !full || !paid;
    sw.append(cb, Object.assign(document.createElement("span"), { className: "knob" }));
    cb.onchange = async () => {
      // Installs, index builds and sealing take turns (arcsvc::SEAL_NOTICE): say so before sealing is switched on.
      if (cb.checked && !confirm(`Switch Earn ARCADE on for ${st.name}?\n\nInstall every coin and index you want first. Sealing reads the whole database hard, so installs, index builds and sealing take turns: sealing waits until every install and index build here is done, and anything you install later pauses sealing (the segment being sealed finishes first, which can take a few minutes).`)) { cb.checked = false; return; }
      cb.disabled = true;
      try { await api("arc.earn", { chain: st.key, on: cb.checked }); msg(cb.checked ? `Earn ARCADE is on for ${st.name}: sealing starts at block 0 once every install and index build here is done.` : `Earn ARCADE is off for ${st.name}.`); }
      catch (err) { cb.checked = !cb.checked; msg(err.message, true); }
      cb.disabled = !full || !paid; earnBox(st);
    };
    const title = document.createElement("div"); title.className = "earn-h";
    title.append(Object.assign(document.createElement("img"), { src: "coins/arctest.png", alt: "" }), Object.assign(document.createElement("b"), { textContent: "Earn ARCADE" }), sw);
    // This arcade's earning light (the whole arcade's, not this coin's alone; details on the ARCADE chain's panel).
    api("arc.earning").then((x) => {
      if (!x || !x.light) return;
      title.insertBefore(Object.assign(document.createElement("span"), { className: `edot ${x.light}`, title: `${x.why} (details: the ARCADE chain in Chains & Coins)` }), sw);
    }).catch(() => {});
    const line = document.createElement("div"); line.className = "earn-line";
    const bar = document.createElement("div"); bar.className = "bar"; const fill = document.createElement("i"); bar.append(fill);
    let pct = 0, famRows = [];
    if (!paid) line.textContent = `Not paid on this network: the ARCADE chain doesn't list ${st.name}, so its data earns nothing.`;
    else if (!full) line.textContent = `Needs ${st.name} kept in full: its whole database is sealed.`;
    else if (!e.on) line.textContent = `Seal ${st.name}'s whole database (one sealed copy, read by unsealing) and earn ARCADE for holding it.`;
    // On (the default for a coin kept in full), but no ARCADE chain runs here: nothing can be sealed or measured yet
    // (2026-11-28: a new arcade read "on" with no numbers at all).
    else if (e.running === false) line.textContent = `Earn ARCADE is on for ${st.name}, but the ARCADE chain isn't running on this arcade, so nothing is sealed yet. Install the ARCADE chain in Chains & Coins: sealing starts once it runs and every install and index build here is done.`;
    else {
      // The blocks and every index together: one bar, each family weighed by its size (an empty ledger counts for
      // nothing; 2026-11-28 the height-weighed bar read 86% with the blocks and the ord index a third done). An older
      // arcade without sizes: by heights, as before.
      const ix = e.indexes || [];
      const fams = [{ name: "blocks", sealed_to: e.sealed_to, of: e.of, bytes_sealed: e.bytes_sealed, bytes: e.bytes }, ...ix];
      const sized = fams.every((f) => f.bytes != null) && fams.some((f) => f.bytes > 0);
      const done = sized ? fams.reduce((a, f) => a + f.bytes_sealed, 0) : fams.reduce((a, f) => a + f.sealed_to, 0);
      const all = sized ? fams.reduce((a, f) => a + f.bytes, 0) : fams.reduce((a, f) => a + f.of, 0);
      pct = all ? Math.min(100, (done * 100) / all) : 0;
      const share = e.total_weight ? ((e.weight * 100) / e.total_weight).toFixed(2) : "0";
      const now = e.sealing?.what ? ` · now sealing ${e.sealing.what.replace(new RegExp(`^${st.key} `), "")}` : "";
      // Waiting its turn (an install or an index build here comes first): say what it waits for.
      const waiting = e.state && e.state.code === "waiting_install" ? `Sealing waits its turn: ${e.state.why}. ` : "";
      const left = sized && pct < 100 ? sealEta(st.key, done, all) : "";
      line.textContent = e.note ? e.note
        : `${waiting}${pct >= 100 ? "All sealed" : "Sealing"} · ${pct.toFixed(1)}%${sized ? ` · ${mib(done)} of ${mib(all)}` : ""}${left}${now} · earning with ${mib(e.weight)} (${share}% of all weight)`;
      // One small bar a family with anything in it, like the install's stages.
      famRows = fams.filter((f) => !sized || f.bytes > 0).map((f) => {
        const fp = sized ? (f.bytes ? (f.bytes_sealed * 100) / f.bytes : 100) : f.of ? (f.sealed_to * 100) / f.of : 0;
        const r = document.createElement("div"); r.className = "earn-fam";
        const t = document.createElement("div"); t.className = "earn-line small";
        t.textContent = `${f.name} · ${fp >= 100 ? "sealed" : `${Math.min(100, fp).toFixed(1)}%`} · to block ${fmtN(f.sealed_to)} of ${fmtN(f.of)}${sized ? ` · ${mib(f.bytes)}` : ""}`;
        const b = document.createElement("div"); b.className = "bar"; const i = document.createElement("i"); i.style.width = Math.min(100, fp) + "%"; b.append(i);
        r.append(t, b);
        return r;
      });
    }
    fill.style.width = pct + "%";
    // Where pay stands, and what doesn't earn: one small line each.
    const notes = [];
    const unpaid = paid && full ? e.unpaid_indexes || [] : [];
    for (const u of unpaid) notes.push(`${u.index} index: ${u.why}.`);
    if (e.on && full && paid && e.running !== false) {
      for (const f of [{ name: "blocks", catalog: e.catalog }, ...(e.indexes || [])]) if (f.catalog?.note) notes.push(`${f.name}: ${f.catalog.note}.`);
      const reps = e.registration?.replicas || [];
      const next = reps.filter((r) => r.state === "next batch" || r.state === "challenge window");
      if (next.length) notes.push(`${next.length} sealed segment(s) wait to register: the next batch can go in block ${fmtN(Math.max(...next.map((r) => r.batch_at)))} (one batch every ${fmtN(e.pay?.period)} blocks).`);
      // ARCADE #14: how often sealed segments can register at all, said once even when none waits.
      else if (e.pay?.period) notes.push(`Sealed segments register one batch an audit period: every ${fmtN(e.pay.period)} blocks, about ${Math.round(e.pay.period * 150 / 86400)} days.`);
      const reg = reps.filter((r) => r.state === "registering");
      if (reg.length) notes.push(`${reg.length} segment(s) registering: proof due by block ${fmtN(reg[0].proof_by)}.`);
      const unl = reps.filter((r) => r.state === "not listed" || r.state === "offered" || r.state === "other root");
      if (unl.length) notes.push(`${unl.length} sealed segment(s) can't register yet: not listed on the ARCADE chain.`);
      const p = e.pay;
      if (p) notes.push(p.waits === "nothing" ? "No ARCADE accrued yet." : `Accrued ${(p.accrued / 1e8).toLocaleString(undefined, { maximumFractionDigits: 8 })} ARCADE · paid at this arcade's turn, block ${fmtN(p.turn)} of every ${fmtN(p.period)}` +
        (p.next_payout ? ` · next payout block ${fmtN(p.next_payout)}` : "") + (p.why ? ` · ${p.why}` : ""));
    }
    const small = notes.map((t) => Object.assign(document.createElement("div"), { className: "earn-line small", textContent: t }));
    box.replaceChildren(title, line, ...(e.on && full && paid && e.running !== false ? [bar, ...famRows] : []), ...small);
  }

  // Time left sealing a coin, from how fast its sealed bytes grew while this view was open (the last ~30 minutes of
  // samples; nothing said until 5 minutes of them, or while nothing moved).
  const sealSeen = {};
  function sealEta(key, done, all) {
    const now = Date.now(), seen = (sealSeen[key] = (sealSeen[key] || []).filter((x) => now - x[0] < 30 * 60e3 && x[1] <= done));
    seen.push([now, done]);
    const [t0, d0] = seen[0], secs = (now - t0) / 1000;
    if (secs < 300 || done <= d0) return "";
    const s = ((all - done) * secs) / (done - d0), h = Math.round(s / 3600);
    return s < 3600 ? ` · about ${Math.max(1, Math.round(s / 60))} min left` : ` · about ${h < 48 ? `${h} h` : `${Math.floor(h / 24)} d ${h % 24} h`} left`;
  }

  // Your ARCADE earnings (arc.earning), on the ARCADE chain's panel: one light, as the trust dots (green: earning
  // and paid · yellow: earning, nothing paid yet · grey: not earning · red: a problem that costs pay), why, and
  // when the next audits and payout come, at the chain's recent pace.
  const LIGHT_WORD = { green: "Earning and paid", yellow: "Earning · nothing paid yet", grey: "Not earning", red: "Problem: pay at risk" };
  const arcAmt = (sats) => `${(Number(sats || 0) / 1e8).toLocaleString(undefined, { maximumFractionDigits: 2 })} ARCADE`;
  const inTime = (s) => {
    if (s == null) return "";
    const h = Math.round(s / 3600);
    return s < 3600 ? `in ${Math.max(1, Math.round(s / 60))} min` : h < 48 ? `in about ${h} h` : `in about ${Math.floor(h / 24)} d ${h % 24} h`;
  };
  async function earningBox(st) {
    let box = document.getElementById("c-earning");
    if (!box) { box = document.createElement("div"); box.id = "c-earning"; box.className = "earning"; $("c-stages").after(box); }
    if (!st.arcade) { box.hidden = true; return; }
    let e;
    try { e = await api("arc.earning"); } catch (err) { box.hidden = true; return; }
    box.hidden = false;
    const dot = Object.assign(document.createElement("span"), { className: `edot ${e.light}`, title: e.why });
    const head = document.createElement("div"); head.className = "earn-h";
    head.append(dot, Object.assign(document.createElement("b"), { textContent: "Your ARCADE earnings" }),
      Object.assign(document.createElement("span"), { className: "eword", textContent: LIGHT_WORD[e.light] || e.light }));
    const why = Object.assign(document.createElement("div"), { className: "earn-line", textContent: e.why });
    if (!e.on) { box.replaceChildren(head, why); return; }
    const rows = [];
    const row = (k, v) => rows.push([k, v]);
    row("Built up", `${arcAmt(e.accrued)} waiting for the next payout`);
    const acct = e.payout.account;
    const who = acct ? (acct.tag ? `@${acct.tag}` : acct.own ? "this arcade's own wallet" : "an added account") + (acct.own ? " (this arcade's own wallet)" : "")
      : "an account that isn't on this arcade";
    if (e.payout.address) row("Paid to", `${who} · ${e.payout.address} · ${arcAmt(e.payout.balance)} there now`);
    if (e.next_turn != null) row("Next payout", `block ${fmtN(e.next_turn)} · ${inTime(e.next_turn_eta_secs)} · paid only if this period's audits pass`);
    const aud = (e.audits || []).map((a) => `block ${fmtN(a.at)}: ${a.state}${a.state === "ahead" ? ` (${inTime(a.eta_secs)})` : ""}`);
    row("Audits this period", aud.length ? aud.join(" · ") : "none drawn yet (drawn at this arcade's turn)");
    row("Replicas", `${fmtN(e.replicas)} registered · ${mib(e.bytes)}`);
    row("Writes blocks", e.silenced_until ? `not until block ${fmtN(e.silenced_until)}` : e.draw.weight > 0 ? "yes" :
      e.draw.from ? `from block ${fmtN(e.draw.from)} (${inTime(e.draw.from_eta_secs)})` : "after its first passed audit, 200 blocks on");
    const sv = e.serving;
    row("Serving checks", `${fmtN(sv.served)} served · ${fmtN(sv.not_served)} not served${sv.held_times ? ` · pay held ${sv.held_times}×` : ""}`);
    const tbl = document.createElement("div"); tbl.className = "earn-rows";
    for (const [k, v] of rows) tbl.append(Object.assign(document.createElement("div"), { className: "k", textContent: k }), Object.assign(document.createElement("div"), { textContent: v }));
    const pace = Object.assign(document.createElement("div"), { className: "s", textContent: `ARCADE block ${fmtN(e.height)} · about ${Math.round(e.block_secs / 60)} min a block lately (times are estimates)` });
    box.replaceChildren(head, why, tbl, pace);
  }

  function showProgress(st) {
    $("c-progress").hidden = false;
    $("c-title").textContent = st.arcade ? `${st.name} · ${st.state}` : `${st.name} · ${st.mode} · ${st.state}`;
    $("c-stages").replaceChildren(...st.stages.map((s) => {
      const li = document.createElement("li");
      const p = s.pct || 0;
      li.className = (p >= 100 ? "done" : p > 0 ? "run" : "wait") + (s.current ? " now" : "") + (s.info ? " info" : "");
      li.innerHTML = `<div class="sh"><span class="sn"></span><span class="sd"></span></div><div class="bar"><i></i></div>`;
      li.querySelector(".sn").textContent = s.name;
      const per = s.unit === "rows" ? "rows/s" : "blocks/s";
      const rate = s.at == null && s.rate == null ? "" : s.rate == null ? "measuring…" : `${s.rate >= 10 ? Math.round(s.rate).toLocaleString() : s.rate.toFixed(1)} ${per}`;
      li.querySelector(".sd").textContent = s.info ? s.detail : p >= 100 ? `done · ${rate} · ${s.detail}` : `${p.toFixed(1)}% · ${rate}${s.at ? ` · ${s.at.toLocaleString()} of ${(s.of ?? 0).toLocaleString()}` : ""} · ${s.detail}`;
      if (s.current) li.querySelector(".sn").textContent = `${s.name} (now)`;
      li.querySelector(".bar > i").style.width = p + "%";
      // Remove-index buttons on index stages.
      const ix = s.index;
      if (ix && !(st.home && (ix === "ledger" || ix === "addresses"))) {
        const b = document.createElement("button"); b.textContent = "Remove index"; b.className = "small";
        b.onclick = async () => { try { await api("chains.index_remove", { key: st.key, index: ix }); msg(`Removing the ${s.name} index…`); refresh(); } catch (e) { msg(e.message, true); } };
        li.querySelector(".sh").append(b);
      }
      return li;
    }));
    copyBox(st);
    earnBox(st);
    earningBox(st);
    driveBox(st);
    // Indexes the chain doesn't have yet: a clear list at the top of the panel (opt-in, one at a time).
    let add = document.getElementById("c-addix");
    if (!add) { add = document.createElement("div"); add.id = "c-addix"; add.className = "addix"; $("c-stages").before(add); }
    const info = chains.find((x) => x.key === st.key) || {};
    const have = st.indexes || [];
    const can = st.arcade ? [] : st.mode === "chain" ? INDEXES.filter(([k]) => k === "addresses" && !have.includes(k))
      : st.mode === "full" || st.mode === "shared"
      ? INDEXES.filter(([k, , , ok, needs]) => ok && !have.includes(k) && (needs !== "ord" || info.ord) && (k !== "tokens" || info.tokens)
          && (needs !== "runes" || info.runes) && (needs !== "dunes" || info.dunes) && (needs !== "dogefeed" || info.dogefeed)) : [];
    add.replaceChildren(...(can.length ? [Object.assign(document.createElement("h3"), { textContent: `Indexes you can add to ${st.name}` })] : []),
      ...can.map(([k, t, d]) => {
        const row = document.createElement("div"); row.className = "addrow";
        const xs = info.sizes?.indexes?.[k];
        const name = k === "tokens" && info.tokens ? `${info.tokens} tokens` : t;
        const txt = document.createElement("div");
        txt.innerHTML = "<b></b><small></small>";
        txt.querySelector("b").textContent = name;
        txt.querySelector("small").textContent = d + (xs ? ` · about ${size(xs.bytes)}` : "");
        const b = document.createElement("button"); b.className = "primary"; b.textContent = "Add";
        b.onclick = async () => {
          b.disabled = true;
          try {
            const r = await api("chains.index_add", { key: st.key, index: k });
            msg(r.rebuilding ? `Adding ${name}: the ord index is rebuilt from its start with it.` : r.resync ? `Adding ${name}: the chain is fetched again with it built in.` : `Adding ${name}. Its progress shows below.`);
            refresh();
          } catch (e) { b.disabled = false; msg(e.message, true); }
        };
        row.append(txt, b);
        return row;
      }));
    $("c-pause").hidden = !!st.home || !!st.arcade; $("c-stop").hidden = !!st.home;
    $("c-pause").textContent = st.state === "paused" ? "Resume" : "Pause";
    $("c-pause").dataset.paused = st.state === "paused" ? "1" : "";
  }

  $("c-close").onclick = $("c-cancel").onclick = () => { $("c-installer").hidden = true; watching = null; };
  $("c-go").onclick = install;
  $("c-pause").onclick = async () => {
    if (!watching) return;
    const paused = $("c-pause").dataset.paused === "1";      // not the label: it may be shown in another language
    try { showProgress(await api(paused ? "chains.resume" : "chains.pause", { key: watching })); } catch (e) { msg(e.message, true); }
  };
  let armed = false;
  $("c-stop").onclick = async () => {
    if (!watching) return;
    if (!armed) { armed = true; $("c-stop").textContent = "Click again to remove the chain and its data"; setTimeout(() => { armed = false; $("c-stop").textContent = "Stop and remove"; }, 4000); return; }
    armed = false;
    try { await api("chains.remove", { key: watching }); msg("Removing the chain and its data…"); watching = null; $("c-progress").hidden = true; refresh(); } catch (e) { msg(e.message, true); }
  };
  // ---------- which chains to use (chains.plan): on first start, and from "Choose chains…" ----------
  const PLAN_MODES = MODES.filter(([k]) => ["full", "shared", "chain"].includes(k));
  let planMode = "full", planTicked = new Set(), planFirst = false, planCore = false;
  const planDirs = {};   // key -> the operator's Core folder for that chain (chains.plan core_dirs)
  const pmsg = (text, bad) => say("cp-msg", text, bad);
  async function openPlan(first) {
    planFirst = !!first;
    try { chains = await api("chains.list"); } catch (e) { return; }
    const anyHidden = chains.some((c) => c.hidden);
    // Ticked: what is installed or queued, and, once chains have been hidden, every chain still shown.
    // The ARCADE chain is borrowed until it is installed (Martin 2026-11-18), like any chain: ticked once installed.
    // The home chain too (Pepecoin testnet): borrowed until it is installed, ticked once installed.
    planTicked = new Set(chains.filter((c) => (c.arcade || c.home) ? c.installed : (c.installed || c.queued || (anyHidden && !c.hidden))).map((c) => c.key));
    $("cp-skip").textContent = planFirst ? "Skip for now" : "Cancel";
    pmsg("");
    renderPlan();
    $("cp-modal").hidden = false;
    $("cp-list").scrollTop = 0;
    $("cp-start").focus({ preventScroll: true });
  }
  function closePlan() { $("cp-modal").hidden = true; }
  function planSize(c) {
    const b = c.sizes?.modes?.[planMode];
    return b == null ? "size not reported yet" : `about ${size(b)}`;
  }
  function renderPlan() {
    const arc = chains.filter((c) => c.arcade), home = chains.filter((c) => c.home), rest = chains.filter((c) => !c.arcade && !c.home);
    const row = (c, fixed, note) => {
      const l = document.createElement("label"); l.className = "cp-row" + (fixed ? " fixed" : "");
      const cb = document.createElement("input"); cb.type = "checkbox";
      cb.checked = fixed || planTicked.has(c.key); cb.disabled = fixed;
      cb.onchange = () => { if (cb.checked) planTicked.add(c.key); else planTicked.delete(c.key); planCoreRender(); planSum(); };
      const n = document.createElement("div"); n.className = "cp-n";
      const b = document.createElement("b"); b.textContent = `${c.name} `;
      const t = document.createElement("span"); t.className = "bt"; t.textContent = TICKERS[c.key] || c.key; b.append(t);
      const sm = document.createElement("small"); sm.textContent = note;
      n.append(b, sm);
      const sz = document.createElement("span"); sz.className = "cp-sz"; sz.textContent = c.installed && !c.arcade ? "" : c.arcade ? "" : planSize(c);
      l.append(cb, coinLogo(c.key, c.name, "div", "logo"), n, sz);
      return l;
    };
    const note = (c) => c.installed ? (c.hidden ? "installed · hidden now" : "installed") : c.queued ? (c.hidden ? `queued #${c.queued} · hidden now` : `queued #${c.queued}`) : c.hidden ? "hidden now" : "";
    $("cp-list").replaceChildren(
      // Installed: stays (Start never removes a chain). Not installed: borrowed from arcades that keep it until ticked.
      ...arc.map((c) => row(c, !!c.installed, c.installed ? "Installed · always shown" : "Borrowed until ticked · ticked, it syncs first")),
      ...home.map((c) => row(c, !!c.installed, c.installed ? "Installed · always shown" : "Borrowed until ticked · ticked, it syncs here")),
      ...rest.map((c) => row(c, false, note(c))));
    $("cp-modes").replaceChildren(...PLAN_MODES.map(([k, t, d]) => {
      const l = document.createElement("label"); l.className = "mode" + (k === planMode ? " sel" : "");
      l.innerHTML = `<input type="radio" name="cp-mode" ${k === planMode ? "checked" : ""}><b></b><small></small>`;
      l.querySelector("b").textContent = t; l.querySelector("small").textContent = d;
      l.querySelector("input").onchange = () => { planMode = k; renderPlan(); };
      return l;
    }));
    planCoreRender();
    planSum();
  }
  // "Do you already run a Core node…": Yes shows a folder box for each new chain ticked.
  function planCoreRender() {
    for (const l of $("cp-core-pick").querySelectorAll("label")) {
      const on = (l.querySelector("input").value === "yes") === planCore;
      l.classList.toggle("sel", on); l.querySelector("input").checked = on;
      l.onclick = () => { planCore = l.querySelector("input").value === "yes"; planCoreRender(); };
    }
    const fresh = chains.filter((c) => planTicked.has(c.key) && !c.installed && !c.queued && !c.arcade && !c.home);
    $("cp-core-dirs").hidden = !planCore;
    $("cp-core-dirs").replaceChildren(...(planCore ? fresh.map((c) => {
      const l = document.createElement("label"); l.className = "cp-core";
      const b = document.createElement("b"); b.textContent = `${c.name} Core folder`;
      const i = document.createElement("input"); i.type = "text"; i.spellcheck = false; i.autocomplete = "off";
      i.placeholder = "Leave empty if you don't run it"; i.value = planDirs[c.key] || "";
      i.oninput = () => { planDirs[c.key] = i.value; };
      l.append(b, i);
      return l;
    }) : []));
    if (planCore && !fresh.length) $("cp-core-dirs").textContent = "Tick a chain that isn't installed yet first.";
  }
  function planSum() {
    const fresh = chains.filter((c) => planTicked.has(c.key) && !c.installed && !c.queued);
    const known = fresh.map((c) => c.sizes?.modes?.[planMode]).filter((b) => b != null);
    const total = known.reduce((a, b) => a + b, 0);
    const unknown = fresh.length - known.length;
    $("cp-sum").textContent = !fresh.length ? "Nothing new to queue: Start only hides the unticked chains."
      : `${fresh.length} chain${fresh.length === 1 ? "" : "s"} to queue, smallest first${known.length ? `: about ${size(total)} in all` : ""}${unknown ? ` (${unknown} not reported yet, queued last)` : ""}. Chains grow, so leave room.`;
  }
  $("cp-start").onclick = async () => {
    $("cp-start").disabled = true;
    try {
      const core_dirs = {};
      if (planCore) for (const k of planTicked) if ((planDirs[k] || "").trim()) core_dirs[k] = planDirs[k].trim();
      const r = await api("chains.plan", { keys: [...planTicked], mode: planMode, core_dirs });
      closePlan();
      const q = (r.queued || []).map((k) => (chains.find((x) => x.key === k) || {}).name || k);
      bmsg(q.length ? `Queued, in this order: ${q.join(", ")}. They sync one at a time${r.arcade || chains.some((c) => c.arcade && c.installed) ? ", after the ARCADE chain" : ""}.` : "Your chains are chosen.", false);
      refresh();
    } catch (e) { pmsg(e.message, true); }
    $("cp-start").disabled = false;
  };
  $("cp-skip").onclick = async () => {
    if (planFirst) { try { await api("chains.plan", { skip: true }); } catch (e) { /* asked again next start */ } }
    closePlan();
  };
  $("cp-modal").addEventListener("keydown", (e) => { if (e.key === "Escape") $("cp-skip").click(); });
  $("c-plan-open").onclick = () => openPlan(false);
  // First start goes straight to Home's wallet and @handle steps (Martin 2026-11-20: "It should not ask you what chain
  // you want to install"); the chooser opens from "Choose chains…" only.

  document.querySelector('nav button[data-tab="chains"]').addEventListener("click", refresh);
  clearInterval(poll); poll = setInterval(() => { if (!document.getElementById("chains").hidden && document.getElementById("chains").classList.contains("on")) refresh(); }, 2500);
  // #chains/install/<key> opens that coin's install card.
  (async () => {
    const h = (location.hash || "").slice(1).split("/");
    if (h[0] !== "chains" || !["install", "manage"].includes(h[1]) || !h[2]) return;
    await refresh();
    const c = chains.find((x) => x.key === h[2]);
    if (c && !c.installed) { choose(c); reveal(); }
    if (c && c.installed && h[1] === "manage") { manage(c.key); reveal(); }
  })();
  refresh();
})();
