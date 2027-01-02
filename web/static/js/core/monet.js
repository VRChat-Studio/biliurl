/* Dynamic Material You (Monet) palette extraction from the active track cover.
 * Uses same-origin cover endpoints (/vrc/g/c/:slot or /play/vrc/cover) or data URLs
 * so Canvas pixel reads never taint with cross-origin CDN headers. */

const SAMPLE_SIZE = 36;
const HUE_BINS = 24;
const CACHE_LIMIT = 64;

const MANAGED_VARS = [
    '--md-sys-color-primary',
    '--md-sys-color-on-primary',
    '--md-sys-color-primary-container',
    '--md-sys-color-on-primary-container',
    '--md-sys-color-secondary',
    '--md-sys-color-on-secondary',
    '--md-sys-color-secondary-container',
    '--md-sys-color-on-secondary-container',
    '--md-sys-color-tertiary',
    '--md-sys-color-on-tertiary',
    '--md-sys-color-tertiary-container',
    '--md-sys-color-on-tertiary-container',
    '--md-sys-color-surface',
    '--md-sys-color-surface-container-lowest',
    '--md-sys-color-surface-container-low',
    '--md-sys-color-surface-container',
    '--md-sys-color-surface-container-high',
    '--md-sys-color-surface-container-highest',
    '--md-sys-color-on-surface',
    '--md-sys-color-on-surface-variant',
    '--md-sys-color-inverse-primary',
    '--frosted-high',
    '--frosted-border',
    '--monet-glow-1',
    '--monet-glow-2',
    '--monet-glow-3',
];

function rgbToHsl(r, g, b) {
    r /= 255;
    g /= 255;
    b /= 255;
    const max = Math.max(r, g, b);
    const min = Math.min(r, g, b);
    const l = (max + min) / 2;
    const d = max - min;
    if (d === 0) return [0, 0, l];
    const s = d / (1 - Math.abs(2 * l - 1));
    let h;
    if (max === r) h = ((g - b) / d) % 6;
    else if (max === g) h = (b - r) / d + 2;
    else h = (r - g) / d + 4;
    h *= 60;
    if (h < 0) h += 360;
    return [h, s, l];
}

function hueDistance(a, b) {
    const diff = Math.abs(a - b) % 360;
    return diff > 180 ? 360 - diff : diff;
}

function wrapHue(h) {
    return ((Math.round(h) % 360) + 360) % 360;
}

function clamp(value, min, max) {
    return Math.min(max, Math.max(min, value));
}

function hsl(h, s, l, a = 1) {
    const hh = wrapHue(h);
    const ss = Math.round(clamp(s, 0, 100));
    const ll = Math.round(clamp(l, 0, 100));
    return a >= 1 ? `hsl(${hh} ${ss}% ${ll}%)` : `hsl(${hh} ${ss}% ${ll}% / ${a})`;
}

// HSL and OKLCH have different hue angles. Convert hsl(h 100% 50%) via linear sRGB to OKLab.
function oklchHue(h) {
    const channel = offset => {
        const k = (h / 60 + offset) % 6;
        const c = clamp(Math.abs(k - 3) - 1, 0, 1);
        return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
    };
    const r = channel(0), g = channel(4), b = channel(2);
    const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    const labA = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
    const labB = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;
    return wrapHue(Math.atan2(labB, labA) * 180 / Math.PI);
}

function surfaceTokens(h, dark) {
    const hue = oklchHue(h);
    const canvasChroma = dark ? 0.006 : 0.011;
    const panelChroma = dark ? 0.014 : 0.0045;
    const tone = (lightness, chroma = panelChroma, alpha = 1) =>
        `oklch(${lightness}% ${chroma} ${hue}${alpha === 1 ? '' : ` / ${alpha}`})`;

    // The panel uses container in dark mode and lowest in light mode, about 5 L points above the canvas.
    const lowest = dark ? 13 : 99;
    const container = dark ? 19.6 : 95.5;
    return {
        '--md-sys-color-surface': tone(dark ? 14.6 : 94.1, canvasChroma),
        '--md-sys-color-surface-container-lowest': tone(lowest),
        '--md-sys-color-surface-container-low': tone(dark ? 17 : 97),
        '--md-sys-color-surface-container': tone(container),
        '--md-sys-color-surface-container-high': tone(dark ? 24 : 92),
        '--md-sys-color-surface-container-highest': tone(dark ? 28 : 89),
        '--frosted-high': tone(dark ? container : lowest, panelChroma, dark ? 0.92 : 0.94),
        '--frosted-border': 'transparent',
    };
}

/**
 * Extract a Material You seed { primaryHue, chroma, secondaryHue, tertiaryHue, monochrome }
 * from an already-loaded HTMLImageElement.
 */
function extractSeedFromImage(img) {
    const canvas = document.createElement('canvas');
    canvas.width = SAMPLE_SIZE;
    canvas.height = SAMPLE_SIZE;
    const ctx = canvas.getContext('2d', { willReadFrequently: true });
    if (!ctx) return null;
    ctx.drawImage(img, 0, 0, SAMPLE_SIZE, SAMPLE_SIZE);
    let data;
    try {
        data = ctx.getImageData(0, 0, SAMPLE_SIZE, SAMPLE_SIZE).data;
    } catch {
        return null;
    }

    const bins = Array.from({ length: HUE_BINS }, () => ({
        score: 0,
        sinSum: 0,
        cosSum: 0,
        satSum: 0,
        weightSum: 0,
    }));

    let chromaPixels = 0;
    let totalPixels = 0;

    for (let i = 0; i < data.length; i += 4) {
        if (data[i + 3] < 128) continue;
        totalPixels++;
        const [h, s, l] = rgbToHsl(data[i], data[i + 1], data[i + 2]);
        if (l < 0.09 || l > 0.94 || s < 0.09) continue;
        chromaPixels++;

        // Prefer expressive mid-lightness, saturated pixels (Material Color Utilities heuristic).
        const lightnessWeight = 1 - Math.abs(l - 0.52) * 1.45;
        const chromaWeight = 0.25 + s * 1.35;
        const weight = Math.max(0.05, lightnessWeight) * chromaWeight;
        const index = Math.floor((h / 360) * HUE_BINS) % HUE_BINS;
        const rad = (h * Math.PI) / 180;
        const bin = bins[index];
        bin.score += weight;
        bin.sinSum += Math.sin(rad) * weight;
        bin.cosSum += Math.cos(rad) * weight;
        bin.satSum += s * weight;
        bin.weightSum += weight;
    }

    if (!totalPixels || chromaPixels < totalPixels * 0.035) {
        return { primaryHue: 235, chroma: 0.14, secondaryHue: 265, tertiaryHue: 205, monochrome: true };
    }

    // Smooth adjacent hue bins slightly so boundary hues do not split in half.
    const ranked = bins
        .map((bin, i) => {
            const prev = bins[(i + HUE_BINS - 1) % HUE_BINS];
            const next = bins[(i + 1) % HUE_BINS];
            const smoothed = bin.score + (prev.score + next.score) * 0.35;
            const hue = bin.weightSum > 0
                ? wrapHue((Math.atan2(bin.sinSum, bin.cosSum) * 180) / Math.PI)
                : wrapHue((i + 0.5) * (360 / HUE_BINS));
            const sat = bin.weightSum > 0 ? bin.satSum / bin.weightSum : 0.4;
            return { smoothed, score: bin.score, hue, sat };
        })
        .filter(entry => entry.score > 0)
        .sort((a, b) => b.smoothed - a.smoothed);

    const best = ranked[0];
    if (!best) {
        return { primaryHue: 256, chroma: 0.45, secondaryHue: 222, tertiaryHue: 292, monochrome: false };
    }

    const second = ranked.find(entry => entry.score > best.score * 0.22 && hueDistance(entry.hue, best.hue) >= 38);
    const third = ranked.find(
        entry => entry.score > best.score * 0.14 &&
            hueDistance(entry.hue, best.hue) >= 65 &&
            (!second || hueDistance(entry.hue, second.hue) >= 35)
    );

    const primaryHue = best.hue;
    const secondaryHue = second ? second.hue : wrapHue(primaryHue + 34);
    const tertiaryHue = third ? third.hue : wrapHue(primaryHue - 42);
    const chroma = clamp(best.sat, 0.28, 0.88);
    return { primaryHue, chroma, secondaryHue, tertiaryHue, monochrome: false };
}

function buildTokens(seed, dark) {
    const h = seed.primaryHue;
    const h2 = seed.secondaryHue;
    const h3 = seed.tertiaryHue;
    const mono = seed.monochrome;
    // Scale saturation smoothly from the extracted cover chroma while keeping MD3E legibility.
    const k = mono ? 0.22 : clamp(0.62 + seed.chroma * 0.45, 0.65, 1.05);

    if (dark) {
        return {
            '--md-sys-color-primary': hsl(h, 76 * k, 81),
            '--md-sys-color-on-primary': hsl(h, 58 * k, 18),
            '--md-sys-color-primary-container': hsl(h, 48 * k, 33),
            '--md-sys-color-on-primary-container': hsl(h, 86 * k, 92),
            '--md-sys-color-secondary': hsl(h2, 34 * k, 78),
            '--md-sys-color-on-secondary': hsl(h2, 30 * k, 20),
            '--md-sys-color-secondary-container': hsl(h, 28 * k, 22),
            '--md-sys-color-on-secondary-container': hsl(h, 64 * k, 91),
            '--md-sys-color-tertiary': hsl(h3, 56 * k, 74),
            '--md-sys-color-on-tertiary': hsl(h3, 55 * k, 17),
            '--md-sys-color-tertiary-container': hsl(h3, 44 * k, 28),
            '--md-sys-color-on-tertiary-container': hsl(h3, 75 * k, 90),
            ...surfaceTokens(h, dark),
            '--md-sys-color-on-surface': hsl(h, 16 * k, 92),
            '--md-sys-color-on-surface-variant': hsl(h, 14 * k, 68),
            '--md-sys-color-inverse-primary': hsl(h, 52 * k, 46),
            '--monet-glow-1': hsl(h, 82 * k, 56, 0.12),
            '--monet-glow-2': hsl(h2, 76 * k, 52, 0.08),
            '--monet-glow-3': hsl(h3, 72 * k, 60, 0.05),
        };
    }

    return {
        '--md-sys-color-primary': hsl(h, 56 * k, 40),
        '--md-sys-color-on-primary': '#FFFFFF',
        '--md-sys-color-primary-container': hsl(h, 76 * k, 90),
        '--md-sys-color-on-primary-container': hsl(h, 66 * k, 18),
        '--md-sys-color-secondary': hsl(h2, 26 * k, 40),
        '--md-sys-color-on-secondary': '#FFFFFF',
        '--md-sys-color-secondary-container': hsl(h, 44 * k, 89),
        '--md-sys-color-on-secondary-container': hsl(h, 40 * k, 19),
        '--md-sys-color-tertiary': hsl(h3, 52 * k, 36),
        '--md-sys-color-on-tertiary': '#FFFFFF',
        '--md-sys-color-tertiary-container': hsl(h3, 66 * k, 88),
        '--md-sys-color-on-tertiary-container': hsl(h3, 60 * k, 17),
        ...surfaceTokens(h, dark),
        '--md-sys-color-on-surface': hsl(h, 16 * k, 12),
        '--md-sys-color-on-surface-variant': hsl(h, 12 * k, 37),
        '--md-sys-color-inverse-primary': hsl(h, 76 * k, 81),
        '--monet-glow-1': hsl(h, 80 * k, 64, 0.10),
        '--monet-glow-2': hsl(h2, 74 * k, 62, 0.07),
        '--monet-glow-3': hsl(h3, 70 * k, 68, 0.04),
    };
}

function loadSampleImage(url) {
    return new Promise((resolve, reject) => {
        const img = new Image();
        img.decoding = 'async';
        if (!url.startsWith('data:')) img.crossOrigin = 'anonymous';
        img.onload = () => resolve(img);
        img.onerror = () => reject(new Error('Cover sample load failed'));
        img.src = url;
    });
}

export function createMonetController({ doc, signal }) {
    const root = doc.documentElement;
    const view = doc.defaultView;
    const darkMedia = view.matchMedia('(prefers-color-scheme: dark)');
    const cache = new Map();
    let currentKey = '';
    let activeSeed = null;
    let generation = 0;

    const isDark = () => {
        const explicit = root.dataset.theme;
        if (explicit === 'dark') return true;
        if (explicit === 'light') return false;
        return darkMedia.matches;
    };

    function applySeed(seed) {
        activeSeed = seed;
        if (!seed) {
            for (const prop of MANAGED_VARS) root.style.removeProperty(prop);
            delete root.dataset.monet;
            return;
        }
        const tokens = buildTokens(seed, isDark());
        for (const [prop, value] of Object.entries(tokens)) {
            root.style.setProperty(prop, value);
        }
        root.dataset.monet = String(seed.primaryHue);
    }

    const reapply = () => {
        if (activeSeed) applySeed(activeSeed);
    };

    // Re-tint automatically whenever the user flips light/dark or OS polarity changes.
    darkMedia.addEventListener('change', reapply, { signal });
    const observer = new MutationObserver(reapply);
    observer.observe(root, { attributes: true, attributeFilter: ['data-theme'] });
    signal?.addEventListener('abort', () => {
        observer.disconnect();
        applySeed(null);
    }, { once: true });

    async function reset() {
        currentKey = '';
        generation++;
        applySeed(null);
    }

    async function update({ key, candidates = [] }) {
        if (signal?.aborted) return;
        if (!key || !candidates.length) return reset();
        if (key === currentKey) return;
        currentKey = key;
        const token = ++generation;
        const isCurrent = () => !signal?.aborted && token === generation;

        if (cache.has(key)) {
            applySeed(cache.get(key));
            return;
        }

        for (const url of candidates) {
            if (!url) continue;
            try {
                const img = await loadSampleImage(url);
                if (!isCurrent()) return;
                const seed = extractSeedFromImage(img);
                if (seed) {
                    if (cache.size >= CACHE_LIMIT) cache.delete(cache.keys().next().value);
                    cache.set(key, seed);
                    applySeed(seed);
                    return;
                }
            } catch {
                if (!isCurrent()) return;
                // Try the next candidate (e.g., cover slot -> /play/vrc/cover fallback).
            }
        }
        if (isCurrent()) return reset();
    }

    return { update, reset };
}
