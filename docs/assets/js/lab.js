/* ==========================================================================
   nitride-nano — efficiency lab
   A small, dependency-free model + chart. No build step.
   ========================================================================== */
(function () {
  "use strict";

  var $ = function (sel, root) { return (root || document).querySelector(sel); };
  var NS = "http://www.w3.org/2000/svg";
  var reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  /* ---------------------------------------------------------------------
     Bench data (rev 1 + rev 2), straight from the README.
     --------------------------------------------------------------------- */
  var BENCH = [
    { id: "R1-1", group: "rev1", vin: 25,    iin: 7.00,  vout: 36.6, iout: 4.48,  pin: 174.2, pout: 164.0, eta: 94.1 },
    { id: "R1-2", group: "rev1", vin: 40,    iin: 3.61,  vout: 37.1, iout: 3.48,  pin: 144.3, pout: 129.1, eta: 89.5 },
    { id: "R1-3", group: "rev1", vin: 13,    iin: 9.28,  vout: 36.5, iout: 3.00,  pin: 120.6, pout: 109.1, eta: 90.5 },
    { id: "R2-U1", group: "usbc", vin: 28,   iin: 3.96,  vout: 12.4, iout: 8.04,  pin: 110.8, pout: 99.7,  eta: 90.0 },
    { id: "R2-U2", group: "usbc", vin: 36,   iin: 2.29,  vout: 12.4, iout: 6.09,  pin: 82.4,  pout: 75.5,  eta: 91.7 },
    { id: "R2-U3", group: "usbc", vin: 20,   iin: 4.75,  vout: 6.4,  iout: 12.92, pin: 95.0,  pout: 82.7,  eta: 87.0 },
    { id: "R2-X1", group: "xt90", vin: 16,   iin: 10.54, vout: 52.0, iout: 2.97,  pin: 168.6, pout: 154.4, eta: 91.6 },
    { id: "R2-X2", group: "xt90", vin: 13.81, iin: 12.71, vout: 38.6, iout: 4.00, pin: 175.5, pout: 154.4, eta: 88.0 },
    { id: "R2-X3", group: "xt90", vin: 16,   iin: 14.13, vout: 51.7, iout: 4.00,  pin: 226.1, pout: 206.8, eta: 91.5 },
    { id: "R2-X4", group: "xt90", vin: 16,   iin: 14.86, vout: 51.8, iout: 4.20,  pin: 237.8, pout: 217.6, eta: 91.5 },
    { id: "R2-X5", group: "xt90", vin: 14,   iin: 17.20, vout: 51.7, iout: 4.20,  pin: 240.8, pout: 217.1, eta: 90.2 },
    { id: "R2-X6", group: "xt90", vin: 24,   iin: 9.72,  vout: 52.0, iout: 4.18,  pin: 233.3, pout: 217.4, eta: 93.2 },
    { id: "R2-X7", group: "xt90", vin: 36,   iin: 6.42,  vout: 52.4, iout: 4.18,  pin: 231.1, pout: 219.0, eta: 94.8 }
  ];

  /* ---------------------------------------------------------------------
     Loss model.
     P_loss = fixed
            + out * Iout^2
            + in  * Iin^2            (solved implicitly, Iin = (P + loss)/Vin)
            + sw  * (1 - e^(-P/tau)) (switching + core, load-dependent)
            + other * P
            + bb  * P * exp(-((Vout/Vin - 1)/w)^2)
     Coefficients fitted to the ten rev-2 points; sw nudged to reproduce
     the 94.8 % peak, the rest is the light-load shape from the LT8390A curves.
     --------------------------------------------------------------------- */
  var C = {
    fixed: 0.70,
    out: 0.017946,
    in: 0.048235,
    sw: 7.80,
    tau: 40,
    other: 0.00617,
    bb: 0.045,
    bbW: 0.10
  };

  var RAILS = [
    { v: 9,  max: 27,  type: "fixed PDO" },
    { v: 12, max: 36,  type: "fixed PDO" },
    { v: 15, max: 45,  type: "fixed PDO" },
    { v: 20, max: 100, type: "fixed PDO" },
    { v: 28, max: 140, type: "AVS / EPR" },
    { v: 36, max: 180, type: "AVS / EPR" },
    { v: 48, max: 240, type: "AVS / EPR" }
  ];

  var state = { p: 219, vin: 36, vout: 52.4 };

  /* ---------------------------------------------------------------------
     Model functions
     --------------------------------------------------------------------- */
  function bbFactor(vin, vout) {
    var r = vout / vin;
    return Math.exp(-Math.pow((r - 1) / C.bbW, 2));
  }

  function etaAt(p, vin, vout) {
    if (!(p > 0) || !(vin > 0) || !(vout > 0)) return 0;
    var iout = p / vout;
    var A = C.fixed
      + C.out * iout * iout
      + C.sw * (1 - Math.exp(-p / C.tau))
      + C.other * p
      + C.bb * p * bbFactor(vin, vout);
    var k = C.in / (vin * vin);
    var b = 1 - 2 * k * p;
    var c = A + k * p * p;
    var disc = b * b - 4 * k * c;
    var loss;
    if (disc > 0 && k > 0) {
      loss = (2 * c) / (b + Math.sqrt(disc));
    } else {
      // Defensive fallback for pathological inputs: fixed-point iteration.
      loss = A;
      for (var i = 0; i < 12; i++) {
        var iin = (p + loss) / vin;
        loss = A + C.in * iin * iin;
      }
    }
    var eta = p / (p + loss);
    return Math.max(0, Math.min(0.999, eta));
  }

  function operatingPoint(p, vin, vout) {
    var eta = etaAt(p, vin, vout);
    var iout = p / vout;
    var pin = p > 0 ? p / eta : C.fixed;
    var iin = pin / vin;
    var loss = pin - p;
    var parts = {
      fixed: C.fixed,
      out: C.out * iout * iout,
      in: C.in * iin * iin,
      sw: C.sw * (1 - Math.exp(-p / C.tau)),
      other: C.other * p,
      bb: C.bb * p * bbFactor(vin, vout)
    };
    return {
      p: p, vin: vin, vout: vout, eta: eta, pin: pin, iin: iin,
      iout: iout, loss: loss, parts: parts
    };
  }

  function envelope(vin, vout) {
    var pmax = 0;
    for (var p = 1; p <= 240; p += 1) {
      var op = operatingPoint(p, vin, vout);
      if (op.iout > 20.0001 || op.iin > 20.0001) break;
      pmax = p;
    }
    return Math.min(240, pmax);
  }

  function modeOf(vin, vout) {
    var r = vout / vin;
    if (r < 0.88) return "buck";
    if (r > 1.12) return "boost";
    return "bb";
  }

  function suggestRail(p, vout) {
    var target = vout >= 24 ? 0.7 * vout : 1.55 * vout;
    var candidates = RAILS.filter(function (r) {
      return r.max >= p * 1.001 && p <= envelope(r.v, vout) + 0.05;
    });
    if (!candidates.length) return null;
    candidates.sort(function (a, b) {
      var abb = modeOf(a.v, vout) === "bb" ? 1 : 0;
      var bbb = modeOf(b.v, vout) === "bb" ? 1 : 0;
      if (abb !== bbb) return abb - bbb;
      return Math.abs(a.v - target) - Math.abs(b.v - target);
    });
    return candidates[0];
  }

  /* ---------------------------------------------------------------------
     DOM
     --------------------------------------------------------------------- */
  var pout = $("#pout");
  var vin = $("#vin");
  var vout = $("#vout");
  if (!pout || !vin || !vout || !$("#eff-chart")) return;

  var els = {
    poutOut: $("#pout-out"), vinOut: $("#vin-out"), voutOut: $("#vout-out"),
    modeChip: $("#lab-mode-chip"), mode: $("#lab-mode"),
    eta: $("#eta-val"), etaCaption: $("#eta-caption"),
    outV: $("#out-v"), outI: $("#out-i"), inP: $("#in-p"), lossW: $("#loss-w"),
    pdRail: $("#pd-rail"), pdTrack: $("#pd-track"),
    lossTotal: $("#loss-total"), lossBar: $("#loss-bar"),
    warning: $("#lab-warning"), warningText: $("#lab-warning-text"),
    chartCond: $("#chart-cond"), chart: $("#eff-chart"),
    chartDesc: $("#chart-desc"), tip: $("#chart-tip"),
    sweep: $("#lab-sweep"), track: $("#lab-track"),
    oledVout: $("#oled-vout"), oledIout: $("#oled-iout"), oledPout: $("#oled-pout"),
    oledEta: $("#oled-eta"), oledMode: $("#oled-mode"), oledRail: $("#oled-rail")
  };
  var seg = {
    out: $("#seg-out"), in: $("#seg-in"), sw: $("#seg-sw"),
    other: $("#seg-other"), fixed: $("#seg-fixed"), bb: $("#seg-bb")
  };
  var lgs = {
    out: $("#lg-out"), in: $("#lg-in"), sw: $("#lg-sw"),
    other: $("#lg-other"), fixed: $("#lg-fixed"), bb: $("#lg-bb")
  };

  /* chart geometry */
  var VB = { w: 800, h: 420 };
  var M = { l: 54, r: 20, t: 22, b: 46 };
  var X_MIN = 0, X_MAX = 240, Y_MIN = 40, Y_MAX = 100;
  function sx(p) { return M.l + (p - X_MIN) / (X_MAX - X_MIN) * (VB.w - M.l - M.r); }
  function sy(e) {
    var pct = Math.max(Y_MIN, Math.min(Y_MAX, e * 100));
    return M.t + (Y_MAX - pct) / (Y_MAX - Y_MIN) * (VB.h - M.t - M.b);
  }
  function fmt(n, d) { return Number(n).toFixed(d == null ? 1 : d); }

  function svg(tag, attrs, parent) {
    var node = document.createElementNS(NS, tag);
    if (attrs) for (var k in attrs) if (Object.prototype.hasOwnProperty.call(attrs, k)) node.setAttribute(k, attrs[k]);
    if (parent) parent.appendChild(node);
    return node;
  }

  function clear(node) { while (node && node.firstChild) node.removeChild(node.firstChild); }

  /* ---------------------------------------------------------------------
     Chart scaffolding
     --------------------------------------------------------------------- */
  var gridG = $("#eff-grid");
  var curveG = $("#eff-curve");
  var measuredG = $("#eff-measured");
  var markerG = $("#eff-marker");
  var hoverG = $("#eff-hover");
  var hoverLine = $("#hover-line");
  var hoverDot = $("#hover-dot");

  function isNarrow() {
    return window.matchMedia("(max-width: 600px)").matches;
  }

  function buildGrid() {
    if (!gridG) return;
    clear(gridG);
    var i, y, x, t;
    var xStep = isNarrow() ? 80 : 40;
    var yStep = isNarrow() ? 20 : 10;
    for (i = Y_MIN; i <= Y_MAX; i += yStep) {
      y = sy(i / 100);
      svg("line", { x1: M.l, x2: VB.w - M.r, y1: y, y2: y, "class": "grid-line" }, gridG);
      t = svg("text", { x: M.l - 10, y: y + 3, "text-anchor": "end", "class": "axis-label" }, gridG);
      t.textContent = i + "%";
    }
    for (i = X_MIN; i <= X_MAX; i += xStep) {
      x = sx(i);
      svg("line", { x1: x, x2: x, y1: M.t, y2: VB.h - M.b, "class": "grid-line grid-line--x" }, gridG);
      t = svg("text", { x: x, y: VB.h - M.b + 18, "text-anchor": "middle", "class": "axis-label" }, gridG);
      t.textContent = i;
    }
    svg("line", { x1: M.l, x2: VB.w - M.r, y1: VB.h - M.b, y2: VB.h - M.b, "class": "axis-line" }, gridG);
    svg("line", { x1: M.l, x2: M.l, y1: M.t, y2: VB.h - M.b, "class": "axis-line" }, gridG);
    t = svg("text", { x: VB.w - M.r, y: VB.h - 8, "text-anchor": "end", "class": "axis-unit" }, gridG);
    t.textContent = "OUTPUT POWER (W)";
    t = svg("text", { x: M.l, y: 12, "class": "axis-unit" }, gridG);
    t.textContent = "EFFICIENCY (%)";
  }

  function pathFrom(points) {
    var d = "";
    for (var i = 0; i < points.length; i++) {
      d += (i ? "L" : "M") + fmt(points[i][0], 2) + " " + fmt(points[i][1], 2);
    }
    return d;
  }

  function drawMeasured() {
    if (!measuredG) return;
    clear(measuredG);
    BENCH.forEach(function (b) {
      if (b.pout > X_MAX || b.eta < Y_MIN) return;
      var match = Math.abs(b.vin - state.vin) <= Math.max(1.5, state.vin * 0.05) &&
                  Math.abs(b.vout - state.vout) <= Math.max(1.2, state.vout * 0.04);
      var c = svg("circle", {
        cx: sx(b.pout), cy: sy(b.eta / 100), r: match ? 5 : 3.2,
        "class": "measured-point" + (match ? " measured-point--match" : "")
      }, measuredG);
      var title = svg("title", {}, c);
      title.textContent = b.id + " · " + fmt(b.vin, b.vin % 1 ? 2 : 0) + " V → " +
        fmt(b.vout, 1) + " V · " + fmt(b.pout, 1) + " W · " + fmt(b.eta, 1) + " %";
    });
  }

  function drawChart() {
    if (!curveG || !markerG) return;
    clear(curveG);
    clear(markerG);

    var pmax = envelope(state.vin, state.vout);
    var solid = [], beyond = [], p;
    var start = 0.6;
    var step = 1;
    if (pmax > start) {
      for (p = start; p <= pmax; p += step) {
        solid.push([sx(p), sy(etaAt(p, state.vin, state.vout))]);
      }
      if (solid.length) solid.push([sx(pmax), sy(etaAt(pmax, state.vin, state.vout))]);
    }
    if (pmax < X_MAX) {
      beyond.push([sx(pmax), sy(etaAt(Math.max(pmax, start), state.vin, state.vout))]);
      for (p = pmax + 2; p <= X_MAX; p += 2) {
        beyond.push([sx(p), sy(etaAt(p, state.vin, state.vout))]);
      }
    }

    // 20 A envelope shading
    if (pmax < X_MAX - 0.5) {
      var bx = sx(pmax);
      svg("rect", {
        x: bx, y: M.t, width: VB.w - M.r - bx, height: VB.h - M.b - M.t,
        "class": "envelope-band"
      }, curveG);
      svg("line", { x1: bx, x2: bx, y1: M.t, y2: VB.h - M.b, "class": "envelope-line" }, curveG);
      var et = svg("text", {
        x: Math.min(bx + 7, VB.w - M.r - 4), y: M.t + 14,
        "text-anchor": bx > VB.w - 190 ? "end" : "start",
        "class": "peak-label"
      }, curveG);
      et.textContent = "20 A limit";
    }

    // gradient fill under the solid part
    if (solid.length > 1) {
      var fill = solid.slice();
      fill.push([sx(pmax), VB.h - M.b]);
      fill.push([sx(start), VB.h - M.b]);
      svg("path", { d: pathFrom(fill) + "Z", "class": "curve-fill" }, curveG);
      svg("path", { d: pathFrom(solid), "class": "curve" }, curveG);
    }
    if (beyond.length > 1) {
      svg("path", { d: pathFrom(beyond), "class": "curve curve--beyond" }, curveG);
    }

    drawMeasured();

    // selected operating point
    var eta = etaAt(state.p, state.vin, state.vout);
    var over = state.p > pmax + 0.5;
    var isOff = state.p <= 0;
    if (!isOff) {
      var mx = sx(state.p), my = sy(eta);
      svg("line", { x1: mx, x2: mx, y1: my, y2: VB.h - M.b, "class": "marker-line" }, markerG);
      var ring = svg("circle", { cx: mx, cy: my, r: 8, "class": "marker-ring" }, markerG);
      var dot = svg("circle", { cx: mx, cy: my, r: 3, "class": "marker-dot" }, markerG);
      if (over) {
        ring.style.stroke = "#f0a35e";
        dot.style.fill = "#f0a35e";
      }
      var label = fmt(state.p, 0) + " W · " + fmt(eta * 100, 1) + " %";
      var anchor = mx > VB.w - 150 ? "end" : (mx < M.l + 80 ? "start" : "middle");
      var lt = svg("text", {
        x: mx + (anchor === "end" ? -2 : (anchor === "start" ? 2 : 0)),
        y: Math.max(M.t + 12, my - 15),
        "text-anchor": anchor, "class": "marker-label"
      }, markerG);
      lt.textContent = label;
      if (over) lt.style.fill = "#f0a35e";
    } else {
      var off = svg("text", { x: M.l + 10, y: VB.h - M.b - 12, "class": "peak-label" }, markerG);
      off.textContent = "0 W · output off";
    }

    if (els.chartDesc) {
      els.chartDesc.textContent = "Efficiency curve for " + fmt(state.vin, 1) + " volts in and " +
        fmt(state.vout, 1) + " volts out: " + fmt(eta * 100, 1) + " percent at " +
        fmt(state.p, 0) + " watts. The 20 amp envelope ends at " + fmt(pmax, 0) + " watts.";
    }
  }

  /* ---------------------------------------------------------------------
     Hover / click on the chart
     --------------------------------------------------------------------- */
  var hoverP = null;

  function pointerP(evt) {
    var r = els.chart.getBoundingClientRect();
    var x = (evt.clientX - r.left) / r.width * VB.w;
    var p = (x - M.l) / (VB.w - M.l - M.r) * (X_MAX - X_MIN) + X_MIN;
    return Math.max(0, Math.min(X_MAX, p));
  }

  function showHover(p, clientX, clientY) {
    if (!hoverG || !els.tip) return;
    hoverP = p;
    var eta = etaAt(p, state.vin, state.vout);
    var x = sx(p), y = sy(eta);
    hoverG.style.display = "";
    hoverLine.setAttribute("x1", x); hoverLine.setAttribute("x2", x);
    hoverLine.setAttribute("y1", y); hoverLine.setAttribute("y2", VB.h - M.b);
    hoverDot.setAttribute("cx", x); hoverDot.setAttribute("cy", y);
    var mode = p <= 0 ? "Off" : modeOf(state.vin, state.vout);
    var modeLabel = mode === "bb" ? "4-switch" : (mode.charAt(0).toUpperCase() + mode.slice(1));
    els.tip.innerHTML = "<b>" + fmt(p, 0) + " W · " + fmt(eta * 100, 1) + " %</b><span>" +
      modeLabel + " · " + fmt(operatingPoint(p, state.vin, state.vout).loss, 1) + " W lost</span>";
    var left = (x / VB.w) * 100;
    var top = (y / VB.h) * 100;
    els.tip.style.left = Math.max(14, Math.min(86, left)) + "%";
    els.tip.style.top = Math.max(20, top) + "%";
    els.tip.classList.add("is-on");
  }

  function hideHover() {
    hoverP = null;
    if (hoverG) hoverG.style.display = "none";
    if (els.tip) els.tip.classList.remove("is-on");
  }

  if (els.chart) {
    els.chart.addEventListener("pointermove", function (e) {
      if (e.pointerType === "touch") return;
      showHover(pointerP(e), e.clientX, e.clientY);
    });
    els.chart.addEventListener("pointerleave", hideHover);
    els.chart.addEventListener("pointerdown", function (e) {
      if (e.pointerType === "touch") showHover(pointerP(e), e.clientX, e.clientY);
    });
    els.chart.addEventListener("click", function (e) {
      var p = Math.round(pointerP(e));
      hideHover();
      setState({ p: p });
    });
    els.chart.addEventListener("keydown", function (e) {
      if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
        e.preventDefault();
        var delta = e.shiftKey ? 20 : 5;
        setState({ p: Math.max(0, Math.min(240, Math.round(state.p) + (e.key === "ArrowRight" ? delta : -delta))) });
      }
    });
    els.chart.setAttribute("tabindex", "0");
    els.chart.setAttribute("role", "img");
  }

  /* ---------------------------------------------------------------------
     UI update
     --------------------------------------------------------------------- */
  function setRangeFill(input) {
    var min = Number(input.min), max = Number(input.max), v = Number(input.value);
    input.style.setProperty("--val", ((v - min) / (max - min) * 100).toFixed(2) + "%");
  }

  function modeLabel() {
    if (state.p <= 0) return { text: "Standby", key: "off" };
    var pmax = envelope(state.vin, state.vout);
    if (state.p > pmax + 0.5) return { text: "Outside 20 A", key: "over" };
    var m = modeOf(state.vin, state.vout);
    if (m === "buck") return { text: "Buck", key: "buck" };
    if (m === "boost") return { text: "Boost", key: "boost" };
    return { text: "4-switch", key: "bb" };
  }

  function setSegment(node, value, total) {
    if (!node) return;
    var pct = total > 0 ? (value / total) * 100 : 0;
    node.style.width = Math.max(0, Math.min(100, pct)).toFixed(2) + "%";
  }

  function update() {
    // Clamp model state to physically meaningful bounds.
    state.p = Math.round(Math.max(0, Math.min(240, state.p)));
    state.vin = Math.round(Math.max(12, Math.min(48, state.vin)) * 2) / 2;
    state.vout = Math.round(Math.max(5, Math.min(60, state.vout)) * 10) / 10;

    var op = operatingPoint(state.p, state.vin, state.vout);
    var pmax = envelope(state.vin, state.vout);
    var mode = modeLabel();
    var pd = suggestRail(state.p, state.vout);
    var off = state.p <= 0;

    // sliders + outputs
    if (pout.value !== String(Math.round(state.p))) pout.value = String(Math.round(state.p));
    if (vin.value !== String(state.vin)) vin.value = String(state.vin);
    if (vout.value !== String(state.vout)) vout.value = String(state.vout);
    setRangeFill(pout); setRangeFill(vin); setRangeFill(vout);

    els.poutOut.innerHTML = fmt(state.p, 0) + '<span class="small">W</span>';
    els.vinOut.innerHTML = fmt(state.vin, 1) + '<span class="small">V</span>';
    els.voutOut.innerHTML = fmt(state.vout, 1) + '<span class="small">V</span>';
    pout.setAttribute("aria-valuetext", fmt(state.p, 0) + " watts output");
    vin.setAttribute("aria-valuetext", fmt(state.vin, 1) + " volts input");
    vout.setAttribute("aria-valuetext", fmt(state.vout, 1) + " volts output");

    // mode
    els.modeChip.setAttribute("data-mode", mode.key);
    els.mode.textContent = mode.text;

    // big number
    els.eta.textContent = off ? "—" : fmt(op.eta * 100, 1);

    // readouts
    els.outV.textContent = fmt(off ? 0 : state.vout, 1);
    els.outI.textContent = fmt(op.iout, 2);
    els.inP.textContent = fmt(op.pin, 1);
    els.lossW.textContent = fmt(op.loss, 1);
    els.lossTotal.textContent = fmt(op.loss, 1) + " W";

    if (!pd) {
      els.pdRail.textContent = "XT90 / DC input";
      els.pdRail.setAttribute("title", "No single USB-C PD rail can carry this operating point.");
    } else {
      els.pdRail.textContent = pd.v + " V · " + pd.type;
      els.pdRail.setAttribute("title", "A USB-C PD rail that can carry this output power.");
    }
    if (els.pdTrack) els.pdTrack.disabled = !pd;

    // loss split
    var total = op.loss;
    setSegment(seg.out, op.parts.out, total);
    setSegment(seg.in, op.parts.in, total);
    setSegment(seg.sw, op.parts.sw, total);
    setSegment(seg.other, op.parts.other, total);
    setSegment(seg.fixed, op.parts.fixed, total);
    setSegment(seg.bb, op.parts.bb, total);
    lgs.out.textContent = fmt(op.parts.out, 2) + " W";
    lgs.in.textContent = fmt(op.parts.in, 2) + " W";
    lgs.sw.textContent = fmt(op.parts.sw, 2) + " W";
    lgs.other.textContent = fmt(op.parts.other, 2) + " W";
    lgs.fixed.textContent = fmt(op.parts.fixed, 2) + " W";
    lgs.bb.textContent = fmt(op.parts.bb, 2) + " W";
    var barLabel = "Estimated loss split: " + fmt(op.loss, 1) + " watts total; input conduction " +
      fmt(op.parts.in, 1) + ", switching and core " + fmt(op.parts.sw, 1) + ", 4-switch penalty " + fmt(op.parts.bb, 1) + " watts.";
    els.lossBar.setAttribute("aria-label", barLabel);

    // envelope warning
    if (!off && state.p > pmax + 0.5) {
      var overIout = state.p / state.vout;
      var overIin = op.iin;
      var why = overIout > 20.02
        ? "That would need " + fmt(overIout, 1) + " A at the output; the design limit is 20 A."
        : "That would need " + fmt(overIin, 1) + " A from the input; the design limit is 20 A.";
      els.warning.hidden = false;
      els.warningText.textContent = "At " + fmt(state.vout, 1) + " V out, the 20 A envelope ends at " +
        fmt(pmax, 0) + " W. " + why + " The dashed part of the curve is a thought experiment, not a promise.";
    } else {
      els.warning.hidden = true;
    }

    // caption
    var cap = fmt(state.vin, 1) + " V in, " + fmt(state.vout, 1) + " V out. ";
    if (off) {
      cap = "Output off. The converter idles at about " + fmt(C.fixed, 1) + " W.";
    } else if (state.p > pmax + 0.5) {
      cap += "Outside the 20 A envelope; the model is showing losses, not a safe operating point.";
    } else if (mode.key === "buck") {
      cap += "Buck-only, duty cycle " + fmt(state.vout / state.vin, 2) + ".";
    } else if (mode.key === "boost") {
      cap += "Boost-only. The LT8390A has room to work.";
    } else {
      cap += "Both bridges switch. This is the lossy middle the firmware tries to avoid.";
    }
    if (!off && pd && Math.abs(pd.v - state.vin) > 0.6) {
      cap += " USB-C at " + fmt(state.p, 0) + " W would want " + pd.v + " V " + pd.type + ".";
    }
    els.etaCaption.textContent = cap;

    els.chartCond.textContent = fmt(state.vin, 1) + " V → " + fmt(state.vout, 1) + " V";

    // chart
    drawChart();

    // OLED mirror
    if (els.oledVout) {
      els.oledVout.textContent = off ? "0.0" : fmt(state.vout, 1);
      els.oledIout.textContent = fmt(op.iout, 2);
      els.oledPout.textContent = fmt(state.p, 1);
      els.oledEta.textContent = off ? "—" : fmt(op.eta * 100, 1);
      els.oledMode.textContent = mode.text.toUpperCase();
      els.oledRail.textContent = fmt(state.vin, 1) + " V IN";
    }

    // preset highlight
    document.querySelectorAll(".preset").forEach(function (btn) {
      var bp = Number(btn.getAttribute("data-p"));
      var bv = Number(btn.getAttribute("data-vin"));
      var bo = Number(btn.getAttribute("data-vout"));
      var active = Math.abs(state.p - bp) < 1 && Math.abs(state.vin - bv) < 0.3 && Math.abs(state.vout - bo) < 0.3;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-pressed", active ? "true" : "false");
    });

    scheduleURL();
  }

  /* ---------------------------------------------------------------------
     State entry points
     --------------------------------------------------------------------- */
  var urlTimer = null;
  function scheduleURL() {
    if (urlTimer) clearTimeout(urlTimer);
    urlTimer = setTimeout(function () {
      if (!window.history || !window.history.replaceState) return;
      var q = "?p=" + Math.round(state.p) + "&vin=" + fmt(state.vin, 1) + "&vout=" + fmt(state.vout, 1);
      try { window.history.replaceState(null, "", q + window.location.hash); } catch (e) { /* file:// */ }
    }, 250);
  }

  function setState(partial, opts) {
    opts = opts || {};
    if (partial.p != null) state.p = partial.p;
    if (partial.vin != null) state.vin = partial.vin;
    if (partial.vout != null) state.vout = partial.vout;
    update();
    if (opts.scroll && !reduced) {
      var target = $("#efficiency");
      if (target) target.scrollIntoView({ behavior: "smooth", block: "start" });
    }
  }

  /* sliders */
  [pout, vin, vout].forEach(function (input) {
    input.addEventListener("input", function () {
      stopSweep();
      var v = Number(input.value);
      if (input === pout) state.p = v;
      else if (input === vin) state.vin = v;
      else state.vout = v;
      hideHover();
      update();
    });
  });

  /* presets and mode-card links */
  document.querySelectorAll("[data-p][data-vin][data-vout]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      stopSweep();
      var inLab = !!btn.closest("#efficiency");
      setState({
        p: Number(btn.getAttribute("data-p")),
        vin: Number(btn.getAttribute("data-vin")),
        vout: Number(btn.getAttribute("data-vout"))
      }, { scroll: !inLab });
    });
  });

  /* sweep */
  var sweepRAF = null, sweepStart = 0, sweepFrom = 0, sweepTo = 240;
  function stopSweep() {
    if (sweepRAF) cancelAnimationFrame(sweepRAF);
    sweepRAF = null;
    if (els.sweep) {
      els.sweep.setAttribute("aria-pressed", "false");
      els.sweep.innerHTML = '<svg width="10" height="10" viewBox="0 0 10 10" fill="none" aria-hidden="true"><path d="M1 5h2M5 1v2M9 5H7M5 9V7" stroke="currentColor" stroke-width="1.2"/><path d="M7 3 9 5 7 7M3 3 1 5l2 2" stroke="currentColor" stroke-width="1.2"/></svg> Sweep 0 → 240 W';
    }
  }
  function startSweep() {
    stopSweep();
    sweepFrom = 0;
    sweepTo = 240;
    state.p = 0;
    sweepStart = performance.now();
    if (els.sweep) {
      els.sweep.setAttribute("aria-pressed", "true");
      els.sweep.textContent = "Stop sweep";
    }
    var dur = reduced ? 1 : 6500;
    function frame(now) {
      var t = Math.min(1, (now - sweepStart) / dur);
      var eased = t < 0.5 ? 2 * t * t : 1 - Math.pow(-2 * t + 2, 2) / 2;
      state.p = sweepFrom + (sweepTo - sweepFrom) * eased;
      update();
      if (t < 1) {
        sweepRAF = requestAnimationFrame(frame);
      } else {
        sweepRAF = null;
        state.p = 240;
        update();
        stopSweep();
      }
    }
    sweepRAF = requestAnimationFrame(frame);
  }
  if (els.sweep) {
    els.sweep.addEventListener("click", function () {
      if (sweepRAF) stopSweep(); else startSweep();
    });
  }

  /* PD tracking */
  function trackPD() {
    var pd = suggestRail(state.p, state.vout);
    if (!pd) return;
    stopSweep();
    setState({ vin: pd.v });
    if (els.pdTrack) {
      var old = els.pdTrack.textContent;
      els.pdTrack.textContent = "Tracked";
      setTimeout(function () { els.pdTrack.textContent = old === "Tracked" ? "Track" : old; }, 1400);
    }
  }
  if (els.pdTrack) els.pdTrack.addEventListener("click", trackPD);
  if (els.track) els.track.addEventListener("click", trackPD);

  /* ---------------------------------------------------------------------
     Bench scatter + table filter
     --------------------------------------------------------------------- */
  function drawBench() {
    var chart = $("#bench-chart");
    var grid = $("#scatter-grid");
    var pts = $("#scatter-pts");
    if (!chart || !grid || !pts) return;

    var W = 800, H = 420, ml = 54, mr = 20, mt = 22, mb = 46;
    var xmin = 0, xmax = 240, ymin = 84, ymax = 96;
    var narrow = isNarrow();
    var xStep = narrow ? 80 : 40;
    var yStep = narrow ? 4 : 2;
    function bx(v) { return ml + (v - xmin) / (xmax - xmin) * (W - ml - mr); }
    function by(v) { return mt + (ymax - v) / (ymax - ymin) * (H - mt - mb); }

    clear(grid); clear(pts);
    var i, y, x, t;
    for (i = ymin; i <= ymax; i += yStep) {
      y = by(i);
      svg("line", { x1: ml, x2: W - mr, y1: y, y2: y, "class": "grid-line" }, grid);
      t = svg("text", { x: ml - 10, y: y + 3, "text-anchor": "end" }, grid);
      t.textContent = i + "%";
    }
    for (i = xmin; i <= xmax; i += xStep) {
      x = bx(i);
      svg("line", { x1: x, x2: x, y1: mt, y2: H - mb, "class": "grid-line" }, grid);
      t = svg("text", { x: x, y: H - mb + 18, "text-anchor": "middle" }, grid);
      t.textContent = i;
    }
    svg("line", { x1: ml, x2: W - mr, y1: H - mb, y2: H - mb, "class": "axis-line" }, grid);
    svg("line", { x1: ml, x2: ml, y1: mt, y2: H - mb, "class": "axis-line" }, grid);
    t = svg("text", { x: W - mr, y: H - 8, "text-anchor": "end", "class": "scatter-axis-title" }, grid);
    t.textContent = "MEASURED OUTPUT POWER (W)";
    t = svg("text", { x: ml, y: 12, "class": "scatter-axis-title" }, grid);
    t.textContent = "MEASURED EFFICIENCY (%)";

    var maxEta = Math.max.apply(null, BENCH.map(function (b) { return b.eta; }));
    BENCH.forEach(function (b) {
      var c = svg("circle", {
        cx: bx(b.pout), cy: by(b.eta), r: narrow ? 6 : 4.5,
        "class": "pt pt--" + b.group,
        "data-group": b.group
      }, pts);
      c.setAttribute("data-id", b.id);
      c.setAttribute("tabindex", "0");
      c.setAttribute("role", "img");
      c.setAttribute("aria-label", b.id + ": " + fmt(b.vin, 2) + " volts to " + fmt(b.vout, 1) + " volts, " + fmt(b.pout, 1) + " watts at " + fmt(b.eta, 1) + " percent");
      if (b.eta === maxEta) {
        var label = svg("text", {
          x: bx(b.pout) - 10, y: by(b.eta) - 10, "text-anchor": "end",
          "class": "pt-label"
        }, pts);
        label.textContent = fmt(b.eta, 1) + "% · peak";
      }
      c.addEventListener("pointerenter", function (e) { showBenchTip(b, e); });
      c.addEventListener("pointerleave", hideBenchTip);
      c.addEventListener("focus", function () {
        var r = c.getBoundingClientRect();
        showBenchTip(b, { clientX: r.left + r.width / 2, clientY: r.top });
      });
      c.addEventListener("blur", hideBenchTip);
    });
  }

  var benchTip = $("#scatter-tip");
  function showBenchTip(b, e) {
    if (!benchTip) return;
    var wrap = $("#scatter-wrap");
    if (!wrap) return;
    var r = wrap.getBoundingClientRect();
    benchTip.innerHTML = "<b>" + b.id + " · " + fmt(b.eta, 1) + " %</b><br>" +
      fmt(b.vin, 2) + " V → " + fmt(b.vout, 1) + " V<br>" +
      fmt(b.pout, 1) + " W out · " + fmt(b.pin, 1) + " W in";
    benchTip.style.left = Math.max(12, Math.min(88, (e.clientX - r.left) / r.width * 100)) + "%";
    benchTip.style.top = Math.max(8, (e.clientY - r.top) / r.height * 100) + "%";
    benchTip.classList.add("is-on");
  }
  function hideBenchTip() { if (benchTip) benchTip.classList.remove("is-on"); }

  document.querySelectorAll(".filter").forEach(function (btn) {
    btn.setAttribute("aria-pressed", btn.classList.contains("is-active") ? "true" : "false");
    btn.addEventListener("click", function () {
      var filter = btn.getAttribute("data-filter");
      document.querySelectorAll(".filter").forEach(function (b) {
        b.classList.toggle("is-active", b === btn);
        b.setAttribute("aria-pressed", b === btn ? "true" : "false");
      });
      document.querySelectorAll("[data-group]").forEach(function (row) {
        if (!row.matches("tr")) return;
        row.classList.toggle("is-hidden", filter !== "all" && row.getAttribute("data-group") !== filter);
      });
      document.querySelectorAll("#scatter-pts .pt").forEach(function (pt) {
        pt.classList.toggle("is-hidden", filter !== "all" && pt.getAttribute("data-group") !== filter);
      });
    });
  });

  /* ---------------------------------------------------------------------
     Initialise
     --------------------------------------------------------------------- */
  (function initFromURL() {
    try {
      var params = new URLSearchParams(window.location.search);
      var p = parseFloat(params.get("p"));
      var v = parseFloat(params.get("vin"));
      var o = parseFloat(params.get("vout"));
      if (isFinite(p)) state.p = Math.max(0, Math.min(240, p));
      if (isFinite(v)) state.vin = Math.max(12, Math.min(48, v));
      if (isFinite(o)) state.vout = Math.max(5, Math.min(60, o));
    } catch (e) { /* no URLSearchParams: keep defaults */ }
  })();

  buildGrid();
  drawBench();
  update();

  var wasNarrow = isNarrow();
  var resizeTimer = null;
  window.addEventListener("resize", function () {
    if (resizeTimer) clearTimeout(resizeTimer);
    resizeTimer = setTimeout(function () {
      var now = isNarrow();
      if (now !== wasNarrow) {
        wasNarrow = now;
        buildGrid();
        drawChart();
        drawBench();
      }
    }, 160);
  });

  // Expose a tiny hook for the rest of the page (not required by the lab itself).
  window.nanoLab = {
    set: function (p, v, o) { setState({ p: p, vin: v, vout: o }, { scroll: false }); },
    state: state,
    etaAt: etaAt,
    envelope: envelope
  };
})();
