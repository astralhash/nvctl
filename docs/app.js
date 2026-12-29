(() => {
  // 0. Mobile Navigation Menu
  const navToggle = document.getElementById("nav-toggle");
  const mobileMenu = document.getElementById("mobile-menu");

  function setMobileMenu(open) {
    if (!navToggle || !mobileMenu) return;
    mobileMenu.hidden = !open;
    navToggle.setAttribute("aria-expanded", String(open));
  }

  if (navToggle && mobileMenu) {
    navToggle.addEventListener("click", () => {
      setMobileMenu(mobileMenu.hidden);
    });
    mobileMenu.querySelectorAll("a").forEach((link) => {
      link.addEventListener("click", () => setMobileMenu(false));
    });
    window.addEventListener("resize", () => {
      if (window.innerWidth > 720 && !mobileMenu.hidden) {
        setMobileMenu(false);
      }
    });
  }

  // 1. Interactive Hero Screenshot Hotspots
  const hotspots = {
    all: {
      visible: false,
      caption: "<strong>Full Control Surface:</strong> Live GPU telemetry, V/F curve undervolting, firmware fan control, driver FPS cap, presets, and FurMark auto-tuning in one native GPUI window.",
    },
    telemetry: {
      visible: true,
      top: "3.6%",
      height: "19.2%",
      cyan: false,
      caption: "<strong>Live Telemetry & Quick Controls:</strong> Real-time Temp, Core Clock & Load, Voltage, VRAM, Power, FPS/W Efficiency, Fans, plus Save/Load Presets, ETW Overlay, and Apply on Startup.",
    },
    sliders: {
      visible: true,
      top: "23.2%",
      height: "32.8%",
      cyan: false,
      caption: "<strong>Exact Sliders & Numeric Inputs:</strong> Dial in Core Offset, Memory Offset (1:1), Power Limit (W), Voltage Boost (%), and Max Clock Cap (MHz) with direct keyboard entry.",
    },
    vf: {
      visible: true,
      top: "55.8%",
      height: "28.4%",
      cyan: true,
      caption: "<strong>Interactive V/F Curve Grid:</strong> Drag the curve in 5 MHz steps and the red Max Clock Cap curtain in 15 MHz steps to undervolt cleanly with live mV savings.",
    },
    autotune: {
      visible: true,
      top: "84.0%",
      height: "15.0%",
      cyan: false,
      caption: "<strong>Auto-Tune (10s FurMark) & Status Bar:</strong> Automated stability stepping for Core, Mem, Core + Mem, or V/F Undervolt with crash-recovery logging.",
    },
  };

  const highlightEl = document.getElementById("hero-highlight");
  const captionEl = document.getElementById("hero-caption-text");
  const pills = document.querySelectorAll(".hotspot-pill");

  function setHotspot(key) {
    const cfg = hotspots[key] || hotspots.all;
    pills.forEach((p) => p.classList.toggle("active", p.dataset.hotspot === key));
    if (captionEl) captionEl.innerHTML = cfg.caption;
    if (!highlightEl) return;

    if (!cfg.visible) {
      highlightEl.classList.remove("visible", "cyan");
    } else {
      highlightEl.style.top = cfg.top;
      highlightEl.style.height = cfg.height;
      highlightEl.classList.toggle("cyan", Boolean(cfg.cyan));
      highlightEl.classList.add("visible");
    }
  }

  pills.forEach((pill) => {
    pill.addEventListener("click", () => setHotspot(pill.dataset.hotspot));
  });

  // 2. CLI Tabs + Copy
  const cliSnippets = {
    undervolt: {
      raw: `# Print live GPU telemetry, offsets, fans, and FPS cap
nvctl status

# Undervolt: +250 MHz core offset with a 2850 MHz boost cap
nvctl oc --core 250 --mem 500 --max-clock 2850

# Reset OC, voltage boost, cap, and power limit to stock
nvctl oc --reset`,
      html: `<span class="tok-comment"># Print live GPU telemetry, offsets, fans, and FPS cap</span>
<span class="tok-cmd">nvctl</span> status

<span class="tok-comment"># Undervolt: +250 MHz core offset with a 2850 MHz boost cap</span>
<span class="tok-cmd">nvctl</span> oc <span class="tok-flag">--core</span> <span class="tok-val">250</span> <span class="tok-flag">--mem</span> <span class="tok-val">500</span> <span class="tok-flag">--max-clock</span> <span class="tok-val">2850</span>

<span class="tok-comment"># Reset OC, voltage boost, cap, and power limit to stock</span>
<span class="tok-cmd">nvctl</span> oc <span class="tok-flag">--reset</span>`,
    },
    fan: {
      raw: `# Upload a 3-point firmware fan curve (temp°C:speed%)
# Persists in GPU firmware after nvctl exits, keeping 0-RPM fan stop below P1
nvctl fan firmware 55:30 75:60 85:90

# Or switch to Auto / fixed Manual %
nvctl fan auto
nvctl fan manual 45`,
      html: `<span class="tok-comment"># Upload a 3-point firmware fan curve (temp°C:speed%)</span>
<span class="tok-comment"># Persists in GPU firmware after nvctl exits, keeping 0-RPM fan stop below P1</span>
<span class="tok-cmd">nvctl</span> fan firmware <span class="tok-val">55:30 75:60 85:90</span>

<span class="tok-comment"># Or switch to Auto / fixed Manual %</span>
<span class="tok-cmd">nvctl</span> fan auto
<span class="tok-cmd">nvctl</span> fan manual <span class="tok-val">45</span>`,
    },
    fps: {
      raw: `# Set anti-cheat-safe global driver FPS cap + Low Latency Mode (NVAPI DRS)
nvctl fps 141 --low-latency on

# Launch only the standalone ETW performance overlay (Ctrl+Shift+O to toggle)
nvctl overlay`,
      html: `<span class="tok-comment"># Set anti-cheat-safe global driver FPS cap + Low Latency Mode (NVAPI DRS)</span>
<span class="tok-cmd">nvctl</span> fps <span class="tok-val">141</span> <span class="tok-flag">--low-latency</span> <span class="tok-val">on</span>

<span class="tok-comment"># Launch only the standalone ETW performance overlay (Ctrl+Shift+O to toggle)</span>
<span class="tok-cmd">nvctl</span> overlay`,
    },
    profiles: {
      raw: `# Save and apply named presets (%APPDATA%\\nvctl\\<name>.json)
nvctl profile save quiet-uv
nvctl profile apply quiet-uv

# Enable / disable elevated apply-on-logon & wake-from-sleep scheduled task
nvctl startup enable
nvctl startup disable`,
      html: `<span class="tok-comment"># Save and apply named presets (%APPDATA%\\nvctl\\&lt;name&gt;.json)</span>
<span class="tok-cmd">nvctl</span> profile save <span class="tok-val">quiet-uv</span>
<span class="tok-cmd">nvctl</span> profile apply <span class="tok-val">quiet-uv</span>

<span class="tok-comment"># Enable / disable elevated apply-on-logon &amp; wake-from-sleep scheduled task</span>
<span class="tok-cmd">nvctl</span> startup enable
<span class="tok-cmd">nvctl</span> startup disable`,
    },
    autotune: {
      raw: `# Run iterative V/F undervolt auto-tune using FurMark 2
nvctl autotune --target efficiency --furmark "C:\\Path\\To\\furmark.exe"

# Multi-GPU systems: target a specific GPU index
nvctl --gpu 0 status`,
      html: `<span class="tok-comment"># Run iterative V/F undervolt auto-tune using FurMark 2</span>
<span class="tok-cmd">nvctl</span> autotune <span class="tok-flag">--target</span> <span class="tok-val">efficiency</span> <span class="tok-flag">--furmark</span> <span class="tok-val">"C:\\Path\\To\\furmark.exe"</span>

<span class="tok-comment"># Multi-GPU systems: target a specific GPU index</span>
<span class="tok-cmd">nvctl</span> <span class="tok-flag">--gpu</span> <span class="tok-val">0</span> status`,
    },
  };

  let activeCli = "undervolt";
  const cliCodeEl = document.getElementById("cli-code");
  const cliTabs = document.querySelectorAll(".cli-tab");
  const cliCopyBtn = document.getElementById("cli-copy-btn");

  function renderCli(key) {
    activeCli = key;
    const item = cliSnippets[key];
    if (!item || !cliCodeEl) return;
    cliCodeEl.innerHTML = item.html;
    cliTabs.forEach((t) => t.classList.toggle("active", t.dataset.cli === key));
  }

  cliTabs.forEach((tab) => {
    tab.addEventListener("click", () => renderCli(tab.dataset.cli));
  });
  renderCli("undervolt");

  async function copyText(text, btn) {
    try {
      await navigator.clipboard.writeText(text);
      const original = btn.textContent;
      btn.textContent = "Copied!";
      btn.classList.add("copied");
      setTimeout(() => {
        btn.textContent = original;
        btn.classList.remove("copied");
      }, 1600);
    } catch {
      // Clipboard API unavailable in some non-secure contexts
    }
  }

  if (cliCopyBtn) {
    cliCopyBtn.addEventListener("click", () => {
      copyText(cliSnippets[activeCli].raw, cliCopyBtn);
    });
  }

  document.querySelectorAll("[data-copy-target]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = document.getElementById(btn.dataset.copyTarget);
      if (target) copyText(target.textContent.trim(), btn);
    });
  });

  // 3. Screenshot Lightbox
  const lightbox = document.getElementById("lightbox");
  const lightboxImg = document.getElementById("lightbox-img");
  const lightboxCaption = document.getElementById("lightbox-caption");
  const lightboxClose = document.getElementById("lightbox-close");

  function openLightbox(src, alt) {
    if (!lightbox || !lightboxImg) return;
    lightboxImg.src = src;
    lightboxImg.alt = alt || "";
    if (lightboxCaption) lightboxCaption.textContent = alt || "";
    lightbox.classList.add("open");
    document.body.style.overflow = "hidden";
  }

  function closeLightbox() {
    if (!lightbox) return;
    lightbox.classList.remove("open");
    document.body.style.overflow = "";
  }

  document.querySelectorAll("[data-lightbox]").forEach((img) => {
    img.addEventListener("click", () => {
      openLightbox(img.getAttribute("src"), img.getAttribute("alt"));
    });
  });

  if (lightboxClose) lightboxClose.addEventListener("click", closeLightbox);
  if (lightbox) {
    lightbox.addEventListener("click", (e) => {
      if (e.target === lightbox) closeLightbox();
    });
  }
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") closeLightbox();
  });
})();
