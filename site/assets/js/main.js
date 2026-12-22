/* PicoChili landing page — vanilla JS, no dependencies, no trackers. */
(function () {
  "use strict";

  var reduceMotion = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  var REPO = "hermespromox/picochili";
  var CACHE_TTL = 60 * 60 * 1000; // 1 hour

  /* ---------- localStorage helpers ---------- */
  function readCache(key) {
    try {
      var raw = window.localStorage.getItem(key);
      if (!raw) return null;
      var parsed = JSON.parse(raw);
      if (!parsed || typeof parsed.ts !== "number") return null;
      return parsed;
    } catch (e) {
      return null;
    }
  }
  function writeCache(key, data) {
    try {
      window.localStorage.setItem(key, JSON.stringify({ ts: Date.now(), data: data }));
    } catch (e) { /* private mode / quota: ignore */ }
  }

  /* ---------- Copy buttons ---------- */
  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      try {
        return navigator.clipboard.writeText(text);
      } catch (e) { /* fall through to execCommand */ }
    }
    return new Promise(function (resolve, reject) {
      try {
        var ta = document.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "");
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.select();
        var ok = document.execCommand("copy");
        document.body.removeChild(ta);
        ok ? resolve() : reject(new Error("copy failed"));
      } catch (err) {
        reject(err);
      }
    });
  }

  function initCopyButtons() {
    var buttons = document.querySelectorAll("[data-copy]");
    Array.prototype.forEach.call(buttons, function (btn) {
      btn.addEventListener("click", function () {
        var scope = btn.closest(".install-box, .step");
        var code = scope ? scope.querySelector("code") : null;
        if (!code) return;
        var original = btn.textContent;
        copyText(code.textContent.trim()).then(function () {
          btn.textContent = "Copied";
          btn.classList.add("is-copied");
          window.setTimeout(function () {
            btn.textContent = original;
            btn.classList.remove("is-copied");
          }, 1600);
        }).catch(function () {
          btn.textContent = "Press Ctrl+C";
          window.setTimeout(function () { btn.textContent = original; }, 1600);
        });
      });
    });
  }

  /* ---------- GitHub stars (cached 1h, no fabricated fallback) ---------- */
  function setStarCounts(count) {
    var nodes = document.querySelectorAll("[data-star-count]");
    var formatted = new Intl.NumberFormat("en-US").format(count);
    Array.prototype.forEach.call(nodes, function (node) {
      node.textContent = formatted;
      node.hidden = false;
    });
  }

  function initStars() {
    var key = "picochili:stars:v1";
    var cached = readCache(key);
    if (cached && cached.data && typeof cached.data.count === "number") {
      setStarCounts(cached.data.count);
      if (Date.now() - cached.ts < CACHE_TTL) return;
    }
    fetch("https://api.github.com/repos/" + REPO, {
      headers: { "Accept": "application/vnd.github+json" },
      cache: "no-store"
    }).then(function (res) {
      if (!res.ok) throw new Error("github api " + res.status);
      return res.json();
    }).then(function (data) {
      if (data && typeof data.stargazers_count === "number") {
        setStarCounts(data.stargazers_count);
        writeCache(key, { count: data.stargazers_count });
      }
    }).catch(function () {
      /* No fabricated number: leave the count hidden, GitHub link remains. */
    });
  }

  /* ---------- GitHub contributors (cached 1h, graceful fallback) ---------- */
  function renderContributors(list) {
    var container = document.getElementById("contributors");
    if (!container) return;
    if (!Array.isArray(list) || list.length === 0) return;
    var shown = list.filter(function (c) { return c && c.login; }).slice(0, 12);
    if (shown.length === 0) return;
    container.textContent = "";
    shown.forEach(function (c) {
      var a = document.createElement("a");
      a.className = "contributor";
      a.href = c.html_url || ("https://github.com/" + c.login);
      a.rel = "noopener";
      a.target = "_blank";

      var monogram = document.createElement("span");
      monogram.className = "monogram";
      monogram.setAttribute("aria-hidden", "true");
      monogram.textContent = c.login.charAt(0).toUpperCase();

      var img = document.createElement("img");
      img.width = 32;
      img.height = 32;
      img.alt = "";
      img.decoding = "async";
      img.src = (c.avatar_url || "") + (c.avatar_url && c.avatar_url.indexOf("?") === -1 ? "?s=64" : "&s=64");
      img.addEventListener("error", function () {
        monogram.hidden = false;
        if (img.parentNode) img.parentNode.replaceChild(monogram, img);
      });

      var name = document.createElement("span");
      name.textContent = c.login;
      a.appendChild(img);
      a.appendChild(name);
      if (typeof c.contributions === "number") {
        var small = document.createElement("small");
        small.textContent = c.contributions + (c.contributions === 1 ? " commit" : " commits");
        a.appendChild(small);
      }
      container.appendChild(a);
      a.insertBefore(monogram, img);
      monogram.hidden = true;
    });
    if (list.length > shown.length) {
      var more = document.createElement("a");
      more.className = "contributor";
      more.href = "https://github.com/" + REPO + "/graphs/contributors";
      more.rel = "noopener";
      more.target = "_blank";
      more.textContent = "+" + (list.length - shown.length) + " more on GitHub";
      container.appendChild(more);
    }
  }

  function initContributors() {
    var key = "picochili:contributors:v1";
    var container = document.getElementById("contributors");
    if (!container) return;
    var cached = readCache(key);
    if (cached && Array.isArray(cached.data)) {
      renderContributors(cached.data);
      if (Date.now() - cached.ts < CACHE_TTL) return;
    }
    fetch("https://api.github.com/repos/" + REPO + "/contributors?per_page=12", {
      headers: { "Accept": "application/vnd.github+json" },
      cache: "no-store"
    }).then(function (res) {
      if (!res.ok) throw new Error("github api " + res.status);
      return res.json();
    }).then(function (data) {
      if (Array.isArray(data)) {
        renderContributors(data);
        writeCache(key, data.map(function (c) {
          return { login: c.login, html_url: c.html_url, avatar_url: c.avatar_url, contributions: c.contributions };
        }));
      }
    }).catch(function () {
      /* Keep the server-rendered fallback link; no fake data. */
    });
  }

  /* ---------- Scroll reveal ---------- */
  function initReveal() {
    if (reduceMotion || !("IntersectionObserver" in window)) return;
    var selectors = [
      ".section-head", ".hardware-card", ".platforms-panel", ".memory-panel",
      ".feature-card", ".channel-grid", ".provider-chips", ".model-card",
      ".bench-table-wrap", ".chart-card", ".disclaimer", ".demo-stage-col",
      ".terminal-wrap", ".step", ".arch-figure", ".star-card", ".link-grid",
      ".contributors-panel"
    ];
    var nodes = document.querySelectorAll(selectors.join(","));
    if (!nodes.length) return;
    var io = new IntersectionObserver(function (entries) {
      entries.forEach(function (entry) {
        if (entry.isIntersecting) {
          entry.target.classList.add("is-visible");
          io.unobserve(entry.target);
        }
      });
    }, { threshold: 0.08, rootMargin: "0px 0px -30px 0px" });
    Array.prototype.forEach.call(nodes, function (node, i) {
      node.classList.add("reveal");
      node.style.transitionDelay = (i % 4) * 45 + "ms";
      io.observe(node);
    });
  }

  /* ---------- Mascot demo ---------- */
  var MASCOT_STATES = {
    idle: {
      label: "STATE // IDLE",
      desc: "Waiting for the next prompt.",
      alt: "PicoChili mascot in its idle state"
    },
    thinking: {
      label: "STATE // THINKING",
      desc: "Planning the next steps before touching a tool.",
      alt: "PicoChili mascot in its thinking state, looking upward"
    },
    coding: {
      label: "STATE // CODING",
      desc: "Writing a fix or reading files inside the workspace.",
      alt: "PicoChili mascot in its coding state, focused on a terminal"
    },
    sleeping: {
      label: "STATE // SLEEPING",
      desc: "Resting between scheduled tasks, ready to wake on a message.",
      alt: "PicoChili mascot in its sleeping state with closed eyes"
    },
    success: {
      label: "STATE // SUCCESS",
      desc: "Task finished and verified.",
      alt: "PicoChili mascot in its success state, celebrating"
    }
  };

  var DEMO_SCRIPT = [
    { state: "idle", pause: 380, parts: [["$ picochili tui", "t-cmd"]] },
    { parts: [["PicoChili 0.2.0 · TUI ready · session demo-7f3a", "t-dim"]], pause: 460 },
    { parts: [], pause: 180 },
    { state: "thinking", parts: [["› you", "t-you"], ["  Check disk space and save a note to MEMORY.md", ""]], pause: 560 },
    { parts: [["[thinking]", "t-think"], [" planning 3 steps", ""]], pause: 620 },
    { state: "coding", parts: [["[tool]", "t-tool"], [" terminal  df -h /        owner approved", ""]], pause: 560 },
    { parts: [["[tool]", "t-tool"], [" read_file MEMORY.md", ""]], pause: 500 },
    { state: "coding", parts: [["[memory]", "t-mem"], [" wrote note → \"Disk 61% full, 21.9 GB free\"", ""]], pause: 560 },
    { state: "success", parts: [["✓ Done in 1.8 s", "t-ok"]], pause: 300 }
  ];

  function initDemo() {
    var mascot = document.getElementById("demo-mascot");
    var label = document.getElementById("demo-state-label");
    var desc = document.getElementById("demo-state-desc");
    var terminal = document.getElementById("demo-terminal");
    var toggle = document.getElementById("demo-toggle");
    var buttons = document.querySelectorAll("[data-mascot-state]");
    if (!mascot || !terminal || !label) return;
    if (toggle) toggle.textContent = "Play demo";

    var running = false;
    var token = null;
    var hasAutoPlayed = false;
    var currentState = "idle";

    function setState(state) {
      var info = MASCOT_STATES[state];
      if (!info) return;
      currentState = state;
      mascot.classList.add("is-swapping");
      window.setTimeout(function () { mascot.classList.remove("is-swapping"); }, 160);
      mascot.src = "assets/mascot/picochili-" + state + ".svg";
      mascot.alt = info.alt;
      label.textContent = info.label;
      if (desc) desc.textContent = info.desc;
      Array.prototype.forEach.call(buttons, function (btn) {
        var active = btn.getAttribute("data-mascot-state") === state;
        btn.classList.toggle("is-active", active);
        btn.setAttribute("aria-pressed", active ? "true" : "false");
      });
    }

    function makeLine(parts) {
      var line = document.createElement("div");
      line.className = "term-line";
      if (!parts || parts.length === 0) {
        line.textContent = " ";
        return line;
      }
      parts.forEach(function (part) {
        var span = document.createElement("span");
        if (part[1]) span.className = part[1];
        span.textContent = part[0];
        line.appendChild(span);
      });
      return line;
    }

    function wait(ms, t) {
      return new Promise(function (resolve) {
        if (t.cancelled) { resolve(); return; }
        var id = window.setTimeout(resolve, ms);
        t.timeouts.push(id);
      });
    }

    function finalFrame() {
      terminal.textContent = "";
      DEMO_SCRIPT.forEach(function (line) {
        terminal.appendChild(makeLine(line.parts));
      });
      setState("success");
    }

    function stopTimers(t) {
      if (!t) return;
      t.cancelled = true;
      t.timeouts.forEach(function (id) { window.clearTimeout(id); });
      t.timeouts = [];
    }

    function cancelDemo(btnText) {
      if (token) stopTimers(token);
      token = null;
      running = false;
      if (toggle) toggle.textContent = btnText || "Play demo";
    }

    function playDemo() {
      if (token) stopTimers(token);
      token = { cancelled: false, timeouts: [] };
      var t = token;
      running = true;
      if (toggle) toggle.textContent = "Stop demo";
      terminal.textContent = "";
      setState("idle");
      terminal.scrollTop = 0;

      var chain = Promise.resolve();
      DEMO_SCRIPT.forEach(function (line, index) {
        chain = chain.then(function () {
          if (t.cancelled) return;
          if (line.state) setState(line.state);
          var lineEl = document.createElement("div");
          lineEl.className = "term-line";
          terminal.appendChild(lineEl);

          var fullText = (line.parts || []).map(function (p) { return p[0]; }).join("");
          var cursor = document.createElement("span");
          cursor.className = "t-cursor";
          cursor.setAttribute("aria-hidden", "true");
          var textNode = document.createTextNode("");
          lineEl.appendChild(textNode);
          lineEl.appendChild(cursor);

          if (!fullText) {
            if (cursor.parentNode) cursor.parentNode.removeChild(cursor);
            textNode.nodeValue = " ";
            return wait(line.pause || 200, t);
          }

          var chars = Array.from(fullText);
          var i = 0;
          function typeNext() {
            if (t.cancelled) return Promise.resolve();
            if (i >= chars.length) {
              if (cursor.parentNode) cursor.parentNode.removeChild(cursor);
              terminal.replaceChild(makeLine(line.parts), lineEl);
              return wait(line.pause || 260, t);
            }
            var step = chars[i] === " " ? 2 : 1;
            i = Math.min(chars.length, i + step);
            textNode.nodeValue = chars.slice(0, i).join("");
            terminal.scrollTop = terminal.scrollHeight;
            return wait(i > 18 ? 12 : 22, t).then(typeNext);
          }
          return typeNext();
        });
      });

      chain.then(function () {
        if (t.cancelled) return;
        running = false;
        token = null;
        if (toggle) toggle.textContent = "Replay demo";
        setState("success");
      });
    }

    if (toggle) {
      toggle.addEventListener("click", function () {
        if (running) {
          cancelDemo("Play demo");
        } else {
          playDemo();
        }
      });
    }

    Array.prototype.forEach.call(buttons, function (btn) {
      btn.addEventListener("click", function () {
        var state = btn.getAttribute("data-mascot-state");
        if (running) cancelDemo("Play demo");
        else if (toggle) toggle.textContent = "Replay demo";
        setState(state);
      });
    });

    /* Preload the other state SVGs after the page settles. */
    window.addEventListener("load", function () {
      Object.keys(MASCOT_STATES).forEach(function (state) {
        var img = new Image();
        img.src = "assets/mascot/picochili-" + state + ".svg";
      });
    });

    if (reduceMotion) {
      /* Static final frame: full transcript (already in HTML) + success mascot. */
      if (toggle) toggle.hidden = true;
      setState("success");
      return;
    }

    /* Auto-play once when the demo scrolls into view. */
    if ("IntersectionObserver" in window) {
      var demoSection = document.getElementById("demo");
      if (demoSection) {
        var demoIO = new IntersectionObserver(function (entries) {
          entries.forEach(function (entry) {
            if (entry.isIntersecting && !hasAutoPlayed) {
              hasAutoPlayed = true;
              demoIO.disconnect();
              playDemo();
            }
          });
        }, { threshold: 0.35 });
        demoIO.observe(demoSection);
      }
    }

    /* If the user switches reduced motion on mid-session, stop and show final frame. */
    if (window.matchMedia) {
      var mq = window.matchMedia("(prefers-reduced-motion: reduce)");
      var onChange = function (ev) {
        if (ev.matches) {
          cancelDemo("Play demo");
          if (toggle) toggle.hidden = true;
          finalFrame();
        } else if (toggle) {
          toggle.hidden = false;
        }
      };
      if (mq.addEventListener) mq.addEventListener("change", onChange);
      else if (mq.addListener) mq.addListener(onChange);
    }
  }

  /* ---------- Boot ---------- */
  function init() {
    initCopyButtons();
    initStars();
    initContributors();
    initDemo();
    initReveal();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
