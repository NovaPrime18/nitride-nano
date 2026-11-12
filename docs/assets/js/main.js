/* ==========================================================================
   nitride-nano — page behaviour
   Dependency-free: header, reveal, counters, board tour, tabs, film, gallery.
   ========================================================================== */
(function () {
  "use strict";

  var $ = function (sel, root) { return (root || document).querySelector(sel); };
  var $$ = function (sel, root) { return Array.prototype.slice.call((root || document).querySelectorAll(sel)); };
  var reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  /* ---------------------------------------------------------------------
     Scroll progress, sticky header, current section
     --------------------------------------------------------------------- */
  var head = $(".site-head");
  var bar = $("#scroll-bar");
  var navLinks = $$(".nav a");
  var targets = navLinks.map(function (a) {
    try { return $(a.getAttribute("href")); } catch (e) { return null; }
  });
  var ticking = false;

  function onScroll() {
    if (ticking) return;
    ticking = true;
    requestAnimationFrame(function () {
      var y = window.scrollY || window.pageYOffset;
      var doc = document.documentElement;
      var max = Math.max(1, doc.scrollHeight - window.innerHeight);
      if (bar) bar.style.width = Math.min(100, (y / max) * 100) + "%";
      if (head) head.dataset.stuck = y > 24 ? "true" : "false";

      var current = null;
      for (var i = 0; i < targets.length; i++) {
        var t = targets[i];
        if (!t) continue;
        if (t.offsetTop <= y + 150 && t.offsetTop + t.offsetHeight > y + 150) {
          current = navLinks[i].getAttribute("href");
        }
      }
      navLinks.forEach(function (a) {
        if (a.getAttribute("href") === current) a.setAttribute("aria-current", "true");
        else a.removeAttribute("aria-current");
      });
      ticking = false;
    });
  }
  window.addEventListener("scroll", onScroll, { passive: true });
  onScroll();

  /* ---------------------------------------------------------------------
     Mobile nav
     --------------------------------------------------------------------- */
  var toggle = $(".nav-toggle");
  if (toggle && head) {
    toggle.addEventListener("click", function () {
      var open = head.dataset.open === "true";
      head.dataset.open = open ? "false" : "true";
      toggle.setAttribute("aria-expanded", open ? "false" : "true");
    });
    head.addEventListener("click", function (e) {
      if (e.target.closest(".nav a")) {
        head.dataset.open = "false";
        toggle.setAttribute("aria-expanded", "false");
      }
    });
    document.addEventListener("click", function (e) {
      if (head.dataset.open !== "true") return;
      if (e.target.closest(".site-head")) return;
      head.dataset.open = "false";
      toggle.setAttribute("aria-expanded", "false");
    });
    document.addEventListener("keydown", function (e) {
      if (e.key === "Escape" && head.dataset.open === "true") {
        head.dataset.open = "false";
        toggle.setAttribute("aria-expanded", "false");
        toggle.focus();
      }
    });
  }

  /* ---------------------------------------------------------------------
     Reveal on scroll
     --------------------------------------------------------------------- */
  var revealItems = $$("[data-reveal]");
  if (revealItems.length) {
    if (reduced || !("IntersectionObserver" in window)) {
      revealItems.forEach(function (el) { el.classList.add("is-in"); });
    } else {
      var ro = new IntersectionObserver(function (entries) {
        entries.forEach(function (entry) {
          if (!entry.isIntersecting) return;
          entry.target.classList.add("is-in");
          ro.unobserve(entry.target);
        });
      }, { rootMargin: "0px 0px -7% 0px", threshold: 0.05 });

      revealItems.forEach(function (el) {
        var parent = el.parentElement;
        var group = parent ? $$("[data-reveal]", parent) : [el];
        var idx = group.indexOf(el);
        el.style.setProperty("--d", Math.min(idx < 0 ? 0 : idx, 4) * 65 + "ms");
        ro.observe(el);
      });
      setTimeout(function () {
        revealItems.forEach(function (el) {
          if (el.classList.contains("is-in")) return;
          if (el.getBoundingClientRect().top < window.innerHeight + 240) el.classList.add("is-in");
        });
      }, 1800);
    }
  }

  /* ---------------------------------------------------------------------
     Count-up numbers
     --------------------------------------------------------------------- */
  var counters = $$("[data-count]");
  function finishCounter(el) {
    var v = parseFloat(el.getAttribute("data-count"));
    var d = parseInt(el.getAttribute("data-decimals") || "0", 10);
    el.textContent = isFinite(v) ? v.toFixed(d) : el.textContent;
  }
  function runCounter(el) {
    var target = parseFloat(el.getAttribute("data-count"));
    var d = parseInt(el.getAttribute("data-decimals") || "0", 10);
    if (!isFinite(target)) return;
    if (reduced) { el.textContent = target.toFixed(d); return; }
    var start = null, dur = 1300;
    function tick(now) {
      if (start === null) start = now;
      var t = Math.min(1, (now - start) / dur);
      var eased = 1 - Math.pow(1 - t, 3);
      el.textContent = (target * eased).toFixed(d);
      if (t < 1) requestAnimationFrame(tick);
      else el.textContent = target.toFixed(d);
    }
    requestAnimationFrame(tick);
  }
  if (counters.length) {
    if (!("IntersectionObserver" in window)) {
      counters.forEach(finishCounter);
    } else {
      var co = new IntersectionObserver(function (entries) {
        entries.forEach(function (entry) {
          if (!entry.isIntersecting) return;
          runCounter(entry.target);
          co.unobserve(entry.target);
        });
      }, { threshold: 0.4 });
      counters.forEach(function (el) { co.observe(el); });
    }
  }

  /* ---------------------------------------------------------------------
     Board tour
     --------------------------------------------------------------------- */
  var HOTSPOTS = [
    {
      tag: "01 / 06 · INPUT",
      title: "USB-C PD input",
      desc: "A TPS26750 PD controller negotiates Fixed PDO, PPS and AVS/EPR contracts up to 48 V. The STM32 can ask for a specific rail rather than accepting the first offer.",
      meta: ["<b>TPS26750</b>", "I²C", "up to 48 V"]
    },
    {
      tag: "02 / 06 · INPUT",
      title: "XT90 input",
      desc: "The DC input bypasses USB-C negotiation entirely. Same power path, up to 20 A — useful when the load needs more than a single PD contract can carry.",
      meta: ["XT90", "12–48 V", "<b>20 A</b>"]
    },
    {
      tag: "03 / 06 · POWER STAGE",
      title: "Four GaN switches",
      desc: "Four EPC2367 eGaN FETs form the buck and boost bridges. They switch at 1 MHz, close to the inductor and ceramic capacitors, keeping the commutation loop short.",
      meta: ["4 × EPC2367", "<b>1 MHz</b>", "100 V"]
    },
    {
      tag: "04 / 06 · MAGNETICS",
      title: "2.2 µH inductor",
      desc: "A Coilcraft XAL1010-222MED carries the full inductor current. On the bench its core was the hottest part of the board at about 90 °C; the FETs stayed near 60 °C.",
      meta: ["XAL1010", "<b>2.2 µH</b>", "~90 °C bench"]
    },
    {
      tag: "05 / 06 · CONTROL",
      title: "STM32G474",
      desc: "The Cortex-M4 runs the CV/CC DACs, the USB-PD stack, the dual INA228 telemetry and the preflight interlock. It also decides which input rail to request.",
      meta: ["170 MHz", "Rust / Embassy", "<b>CV · CC · UI</b>"]
    },
    {
      tag: "06 / 06 · OUTPUT",
      title: "XT90 output",
      desc: "A load switch sequences the output only after the converter reaches its setpoint. The XT90 carries 0–60 V at up to 20 A; an INA228 on a 2 mΩ shunt measures what actually leaves.",
      meta: ["<b>0–60 V</b>", "20 A", "INA228"]
    }
  ];

  var spots = $$(".hotspot");
  var hs = {
    index: $("#hs-index"), title: $("#hs-title"), desc: $("#hs-desc"),
    meta: $("#hs-meta"), panel: $(".hs-panel")
  };

  function selectHotspot(i, focusPanel) {
    var data = HOTSPOTS[i];
    if (!data) return;
    spots.forEach(function (s, idx) {
      var on = idx === i;
      s.classList.toggle("is-active", on);
      s.setAttribute("aria-pressed", on ? "true" : "false");
    });
    if (hs.index) hs.index.textContent = data.tag;
    if (hs.title) hs.title.textContent = data.title;
    if (hs.desc) hs.desc.textContent = data.desc;
    if (hs.meta) {
      hs.meta.innerHTML = data.meta.map(function (m) { return "<span>" + m + "</span>"; }).join("");
    }
    if (focusPanel && hs.panel) {
      hs.panel.classList.remove("is-swap");
      void hs.panel.offsetWidth;
      hs.panel.classList.add("is-swap");
    }
  }

  spots.forEach(function (spot, i) {
    spot.setAttribute("aria-pressed", spot.classList.contains("is-active") ? "true" : "false");
    spot.addEventListener("pointerenter", function () { selectHotspot(i); });
    spot.addEventListener("focus", function () { selectHotspot(i); });
    spot.addEventListener("click", function () { selectHotspot(i, true); });
  });
  if (spots.length) selectHotspot(0);

  /* ---------------------------------------------------------------------
     Firmware terminal tabs
     --------------------------------------------------------------------- */
  var tabs = $$(".term-tab");
  function activateTab(tab) {
    tabs.forEach(function (t) {
      var on = t === tab;
      t.setAttribute("aria-selected", on ? "true" : "false");
      t.setAttribute("tabindex", on ? "0" : "-1");
      var panel = document.getElementById(t.getAttribute("aria-controls"));
      if (panel) {
        panel.classList.toggle("is-active", on);
        if (on) panel.removeAttribute("hidden");
        else panel.setAttribute("hidden", "");
      }
    });
  }
  tabs.forEach(function (tab, i) {
    tab.setAttribute("tabindex", tab.getAttribute("aria-selected") === "true" ? "0" : "-1");
    tab.addEventListener("click", function () { activateTab(tab); });
    tab.addEventListener("keydown", function (e) {
      var dir = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
      if (!dir) return;
      e.preventDefault();
      var next = tabs[(i + dir + tabs.length) % tabs.length];
      next.focus();
      activateTab(next);
    });
  });

  /* ---------------------------------------------------------------------
     Film
     --------------------------------------------------------------------- */
  var frame = $("#video-frame");
  if (frame) {
    var videoId = frame.getAttribute("data-video-id");
    var embed = $("#video-embed");
    var playBtn = $("#video-play");
    var toggleBtn = $("#video-toggle");
    var muteBtn = $("#video-mute");
    var loaded = false;
    var player = null;
    var ready = false;
    var muted = true;
    var userPaused = false;
    var inView = false;
    var playing = false;
    var apiRequested = false;
    var apiFailed = false;
    var fallbackUsed = false;
    var errorBox = $("#video-error");
    var pollTimer = null;

    function showVideoError() {
      setPlaying(false);
      frame.classList.add("is-error");
      if (errorBox) errorBox.hidden = false;
    }

    function setPlaying(on) {
      playing = !!on;
      frame.classList.toggle("is-playing", playing);
      if (playing) {
        frame.classList.remove("is-error");
        if (errorBox) errorBox.hidden = true;
      }
      if (toggleBtn) {
        toggleBtn.setAttribute("aria-pressed", playing ? "true" : "false");
        var label = toggleBtn.querySelector("span");
        if (label) label.textContent = playing ? "Pause" : "Play";
      }
    }

    function setMuted(m) {
      muted = !!m;
      if (muteBtn) {
        muteBtn.setAttribute("aria-pressed", muted ? "true" : "false");
        muteBtn.setAttribute("aria-label", muted ? "Turn sound on" : "Turn sound off");
        var label = muteBtn.querySelector("span");
        if (label) label.textContent = muted ? "Sound off" : "Sound on";
      }
      if (player && ready) {
        try { if (muted) player.mute(); else player.unMute(); } catch (e) {}
      } else if (fallbackUsed) {
        post(muted ? "mute" : "unMute");
      }
    }

    function post(func) {
      var iframe = embed ? embed.querySelector("iframe") : null;
      if (!iframe || !iframe.contentWindow) return;
      try {
        iframe.contentWindow.postMessage(JSON.stringify({ event: "command", func: func, args: [] }), "*");
      } catch (e) {}
    }

    function play() {
      userPaused = false;
      if (!loaded) { load(); return; }
      if (player && ready) {
        try { player.playVideo(); return; } catch (e) {}
      }
      post("playVideo");
      setPlaying(true);
    }

    function pause(manual) {
      if (manual) userPaused = true;
      if (player && ready) {
        try { player.pauseVideo(); return; } catch (e) {}
      }
      post("pauseVideo");
      setPlaying(false);
    }

    function togglePlay() {
      if (!loaded) {
        userPaused = false;
        load();
        return;
      }
      if (playing) pause(true);
      else play();
    }

    function handleFallback() {
      if (!embed || player || fallbackUsed || !loaded) return;
      apiFailed = true;
      fallbackUsed = true;
      embed.innerHTML = "";
      var iframe = document.createElement("iframe");
      var origin = /^https?:$/.test(window.location.protocol) ? "&origin=" + encodeURIComponent(window.location.origin) : "";
      iframe.src = "https://www.youtube-nocookie.com/embed/" + videoId +
        "?autoplay=1&mute=1&loop=1&playlist=" + videoId +
        "&controls=0&modestbranding=1&playsinline=1&rel=0&iv_load_policy=3&enablejsapi=1" + origin;
      iframe.title = "nitride-nano film";
      iframe.allow = "autoplay; encrypted-media; picture-in-picture; fullscreen";
      iframe.setAttribute("loading", "eager");
      iframe.setAttribute("referrerpolicy", "strict-origin-when-cross-origin");
      embed.appendChild(iframe);
    }

    function ensureAPI(cb) {
      if (apiFailed) { cb(false); return; }
      if (window.YT && window.YT.Player) { cb(true); return; }
      if (!apiRequested) {
        apiRequested = true;
        var prev = window.onYouTubeIframeAPIReady;
        window.onYouTubeIframeAPIReady = function () {
          if (typeof prev === "function") { try { prev(); } catch (e) {} }
          if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
        };
        var s = document.createElement("script");
        s.src = "https://www.youtube.com/iframe_api";
        s.async = true;
        s.onerror = function () { apiFailed = true; handleFallback(); };
        document.head.appendChild(s);
        pollTimer = setInterval(function () {
          if (window.YT && window.YT.Player) { clearInterval(pollTimer); pollTimer = null; }
        }, 120);
      }
      var tries = 0;
      var wait = setInterval(function () {
        tries++;
        if (window.YT && window.YT.Player) {
          clearInterval(wait);
          cb(true);
        } else if (apiFailed || tries > 50) {
          clearInterval(wait);
          cb(false);
        }
      }, 100);
    }

    function createPlayer(ok) {
      if (fallbackUsed) return;
      if (!ok || apiFailed) { handleFallback(); return; }
      try {
        var holder = document.createElement("div");
        holder.id = "yt-holder";
        embed.appendChild(holder);
        var vars = {
          autoplay: !reduced ? 1 : 0,
          mute: 1,
          loop: 1,
          playlist: videoId,
          controls: 0,
          modestbranding: 1,
          playsinline: 1,
          rel: 0,
          iv_load_policy: 3,
          enablejsapi: 1
        };
        if (/^https?:$/.test(window.location.protocol)) vars.origin = window.location.origin;
        player = new window.YT.Player(holder, {
          videoId: videoId,
          playerVars: vars,
          events: {
            onReady: function () {
              ready = true;
              try { player.mute(); } catch (e) {}
              if (inView && !userPaused && !reduced) {
                try { player.playVideo(); } catch (e) {}
              }
            },
            onStateChange: function (e) {
              if (e.data === 1) setPlaying(true);
              else if (e.data === 2) setPlaying(false);
              else if (e.data === 0 && !vars.loop) setPlaying(false);
            },
            onError: function () { showVideoError(); }
          }
        });
      } catch (err) {
        handleFallback();
      }
    }

    function load() {
      if (loaded) return;
      loaded = true;
      ensureAPI(createPlayer);
      setTimeout(function () {
        if (!player && !fallbackUsed) handleFallback();
      }, 5500);
    }

    if (playBtn) {
      playBtn.addEventListener("click", function () {
        if (!loaded) { userPaused = false; load(); }
        else play();
      });
    }
    if (toggleBtn) toggleBtn.addEventListener("click", togglePlay);
    if (muteBtn) {
      muteBtn.addEventListener("click", function () {
        setMuted(!muted);
        if (!loaded) return;
      });
    }
    setMuted(true);
    setPlaying(false);

    if ("IntersectionObserver" in window) {
      var vio = new IntersectionObserver(function (entries) {
        entries.forEach(function (entry) {
          inView = entry.isIntersecting;
          if (inView) {
            if (!loaded && !reduced) load();
            else if (loaded && !userPaused && !reduced && muted) {
              if (player && ready) {
                try { player.playVideo(); } catch (e) {}
              } else if (apiFailed) {
                post("playVideo");
              }
            }
          } else if (playing) {
            if (player && ready) {
              try { player.pauseVideo(); } catch (e) {}
            } else {
              post("pauseVideo");
            }
          }
        });
      }, { threshold: 0.42 });
      vio.observe(frame);
    }
  }

  /* ---------------------------------------------------------------------
     Gallery rail + lightbox
     --------------------------------------------------------------------- */
  var rail = $("#rail");
  if (rail) {
    var step = function () {
      var first = rail.querySelector(".rail-item");
      return first ? first.getBoundingClientRect().width + 16 : 360;
    };
    var prev = $("#rail-prev");
    var next = $("#rail-next");
    if (prev) prev.addEventListener("click", function () { rail.scrollBy({ left: -step(), behavior: reduced ? "auto" : "smooth" }); });
    if (next) next.addEventListener("click", function () { rail.scrollBy({ left: step(), behavior: reduced ? "auto" : "smooth" }); });
    rail.addEventListener("keydown", function (e) {
      if (e.key === "ArrowRight") { e.preventDefault(); rail.scrollBy({ left: step(), behavior: reduced ? "auto" : "smooth" }); }
      if (e.key === "ArrowLeft") { e.preventDefault(); rail.scrollBy({ left: -step(), behavior: reduced ? "auto" : "smooth" }); }
    });
  }

  var lightbox = $("#lightbox");
  var lbImg = $("#lb-img");
  var lbCaption = $("#lb-caption");
  if (lightbox && lbImg && typeof lightbox.showModal === "function") {
    $$(".rail-item button").forEach(function (btn) {
      btn.addEventListener("click", function () {
        var full = btn.getAttribute("data-full");
        var cap = btn.getAttribute("data-caption");
        var img = btn.querySelector("img");
        if (!full) return;
        lbImg.src = full;
        lbImg.alt = img ? img.alt : "";
        if (lbCaption) lbCaption.textContent = cap || "";
        lightbox.showModal();
      });
    });
    var lbClose = $("#lb-close");
    if (lbClose) lbClose.addEventListener("click", function () { lightbox.close(); });
    lightbox.addEventListener("click", function (e) {
      if (e.target === lightbox) lightbox.close();
    });
  }

  /* ---------------------------------------------------------------------
     Hero parallax (pointer, fine only)
     --------------------------------------------------------------------- */
  var art = $(".hero-art");
  if (art && !reduced && window.matchMedia("(pointer:fine)").matches) {
    var pTick = false;
    window.addEventListener("pointermove", function (e) {
      if (pTick) return;
      pTick = true;
      requestAnimationFrame(function () {
        var x = (e.clientX / window.innerWidth - 0.5) * 2;
        var y = (e.clientY / window.innerHeight - 0.5) * 2;
        art.style.setProperty("--mx", Math.max(-1, Math.min(1, x)).toFixed(3));
        art.style.setProperty("--my", Math.max(-1, Math.min(1, y)).toFixed(3));
        pTick = false;
      });
    }, { passive: true });
    document.addEventListener("mouseleave", function () {
      art.style.setProperty("--mx", "0");
      art.style.setProperty("--my", "0");
    });
  }

  /* ---------------------------------------------------------------------
     Year
     --------------------------------------------------------------------- */
  $$("[data-year]").forEach(function (el) { el.textContent = new Date().getFullYear(); });
})();
