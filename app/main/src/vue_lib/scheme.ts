import { invoke } from '@tauri-apps/api/core';

// Follows the Caelestia shell colour scheme (generated from the wallpaper), so
// this app changes together with the rest of the desktop — in Dark, Light, and
// System modes alike.

export type ThemePref = 'light' | 'dark' | 'system';

const CACHE_KEY = 'wallpaper-scheme';
const POLL_MS = 2000;

// Caelestia / Material colour role (lowercase, letters only) -> CSS variable.
const ROLE_TO_VAR: Record<string, string> = {
	primary: '--md-primary',
	onprimary: '--md-on-primary',
	primarycontainer: '--md-primary-container',
	onprimarycontainer: '--md-on-primary-container',
	secondary: '--md-secondary',
	onsecondary: '--md-on-secondary',
	secondarycontainer: '--md-secondary-container',
	onsecondarycontainer: '--md-on-secondary-container',
	tertiary: '--md-tertiary',
	tertiarycontainer: '--md-tertiary-container',
	ontertiarycontainer: '--md-on-tertiary-container',
	error: '--md-error',
	onerror: '--md-on-error',
	errorcontainer: '--md-error-container',
	onerrorcontainer: '--md-on-error-container',
	surface: '--md-surface',
	onsurface: '--md-on-surface',
	onsurfacevariant: '--md-on-surface-variant',
	outline: '--md-outline',
	outlinevariant: '--md-outline-variant',
	surfacecontainerlowest: '--md-surface-lowest',
	surfacecontainerlow: '--md-surface-low',
	surfacecontainer: '--md-surface-container',
	surfacecontainerhigh: '--md-surface-high',
	surfacecontainerhighest: '--md-surface-highest',
	inversesurface: '--md-inverse-surface',
	inverseonsurface: '--md-inverse-on-surface',
	inverseprimary: '--md-inverse-primary',
};

const DERIVED_TIERS: Record<string, number> = {
	'--md-surface-low': 4,
	'--md-surface-container': 8,
	'--md-surface-high': 12,
	'--md-surface-highest': 16,
};

type PaletteKeys = {
	primary: string;
	secondary: string;
	tertiary: string;
	neutral: string;
	neutralVariant: string;
	error: string;
};

type Scheme = {
	mode: 'light' | 'dark' | null;
	vars: Record<string, string>;
	keys: PaletteKeys;
};

let scheme: Scheme | null = null;
let lastRaw: string | null = null;

// --- CIE L*C*h (D65) tonal math for opposite-mode Material 3 derivation ---
// CIE L* (0..100) is the exact Tone (T) axis of Material 3's HCT space,
// preserving wallpaper hue and guaranteed WCAG contrast ratios when the app's
// chosen Light/Dark mode differs from Caelestia's active scheme.json mode.

const XN = 0.95047;
const YN = 1.0;
const ZN = 1.08883;

function normalizeHex(value: unknown): string | null {
	if (typeof value !== 'string' || !/^#?[0-9a-f]{6}$/i.test(value)) return null;
	return (value.startsWith('#') ? value : `#${value}`).toLowerCase();
}

function hexToRgb(hex: string): [number, number, number] {
	const clean = hex.startsWith('#') ? hex.slice(1) : hex;
	return [
		parseInt(clean.slice(0, 2), 16) / 255,
		parseInt(clean.slice(2, 4), 16) / 255,
		parseInt(clean.slice(4, 6), 16) / 255,
	];
}

function rgbToHex(r: number, g: number, b: number): string {
	const ch = (v: number) =>
		Math.max(0, Math.min(255, Math.round(v * 255)))
			.toString(16)
			.padStart(2, '0');
	return `#${ch(r)}${ch(g)}${ch(b)}`;
}

function srgbToLinear(c: number): number {
	return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

function linearToSrgb(c: number): number {
	return c <= 0.0031308 ? 12.92 * c : 1.055 * c ** (1 / 2.4) - 0.055;
}

function labF(t: number): number {
	return t > 216 / 24389 ? Math.cbrt(t) : ((24389 / 27) * t + 16) / 116;
}

function labFInv(t: number): number {
	const t3 = t * t * t;
	return t3 > 216 / 24389 ? t3 : (116 * t - 16) / (24389 / 27);
}

function hexToLch(hex: string): [number, number, number] {
	const [r, g, b] = hexToRgb(hex);
	const rl = srgbToLinear(r);
	const gl = srgbToLinear(g);
	const bl = srgbToLinear(b);
	const x = 0.4124564 * rl + 0.3575761 * gl + 0.1804375 * bl;
	const y = 0.2126729 * rl + 0.7151522 * gl + 0.0721750 * bl;
	const z = 0.0193339 * rl + 0.1191920 * gl + 0.9503041 * bl;
	const fx = labF(x / XN);
	const fy = labF(y / YN);
	const fz = labF(z / ZN);
	const L = 116 * fy - 16;
	const a = 500 * (fx - fy);
	const bLab = 200 * (fy - fz);
	return [L, Math.hypot(a, bLab), Math.atan2(bLab, a)];
}

function lchToLinearRgb(L: number, C: number, H: number): [number, number, number] {
	const a = C * Math.cos(H);
	const bLab = C * Math.sin(H);
	const fy = (L + 16) / 116;
	const fx = fy + a / 500;
	const fz = fy - bLab / 200;
	const x = XN * labFInv(fx);
	const y = YN * labFInv(fy);
	const z = ZN * labFInv(fz);
	return [
		3.2404542 * x - 1.5371385 * y - 0.4985314 * z,
		-0.9692660 * x + 1.8760108 * y + 0.0415560 * z,
		0.0556434 * x - 0.2040259 * y + 1.0572252 * z,
	];
}

function toneColor(targetL: number, targetC: number, hueRad: number): string {
	if (targetL <= 0) return '#000000';
	if (targetL >= 100) return '#ffffff';
	let lo = 0;
	let hi = targetC;
	let best = lchToLinearRgb(targetL, 0, hueRad);
	for (let i = 0; i < 18; i++) {
		const mid = (lo + hi) * 0.5;
		const rgb = lchToLinearRgb(targetL, mid, hueRad);
		if (
			rgb[0] >= 0 && rgb[0] <= 1 &&
			rgb[1] >= 0 && rgb[1] <= 1 &&
			rgb[2] >= 0 && rgb[2] <= 1
		) {
			best = rgb;
			lo = mid;
		} else {
			hi = mid;
		}
	}
	return rgbToHex(
		linearToSrgb(Math.max(0, Math.min(1, best[0]))),
		linearToSrgb(Math.max(0, Math.min(1, best[1]))),
		linearToSrgb(Math.max(0, Math.min(1, best[2]))),
	);
}

export function deriveMaterialVars(keys: PaletteKeys, dark: boolean): Record<string, string> {
	const p = hexToLch(keys.primary);
	const s = hexToLch(keys.secondary);
	const te = hexToLch(keys.tertiary);
	const n = hexToLch(keys.neutral);
	const nv = hexToLch(keys.neutralVariant);
	const e = hexToLch(keys.error);

	// Keep subtle tonal tint on surfaces/outlines without muddying greys.
	const nC = Math.min(n[1], 6);
	const nvC = Math.min(nv[1], 10);

	if (dark) {
		return {
			'--md-primary': toneColor(80, p[1], p[2]),
			'--md-on-primary': toneColor(20, p[1], p[2]),
			'--md-primary-container': toneColor(30, p[1], p[2]),
			'--md-on-primary-container': toneColor(90, p[1], p[2]),
			'--md-secondary': toneColor(80, s[1], s[2]),
			'--md-on-secondary': toneColor(20, s[1], s[2]),
			'--md-secondary-container': toneColor(30, s[1], s[2]),
			'--md-on-secondary-container': toneColor(90, s[1], s[2]),
			'--md-tertiary': toneColor(80, te[1], te[2]),
			'--md-tertiary-container': toneColor(30, te[1], te[2]),
			'--md-on-tertiary-container': toneColor(90, te[1], te[2]),
			'--md-error': toneColor(80, e[1], e[2]),
			'--md-on-error': toneColor(20, e[1], e[2]),
			'--md-error-container': toneColor(30, e[1], e[2]),
			'--md-on-error-container': toneColor(90, e[1], e[2]),
			'--md-surface': toneColor(6, nC, n[2]),
			'--md-on-surface': toneColor(90, nC, n[2]),
			'--md-on-surface-variant': toneColor(80, nvC, nv[2]),
			'--md-outline': toneColor(60, nvC, nv[2]),
			'--md-outline-variant': toneColor(30, nvC, nv[2]),
			'--md-surface-lowest': toneColor(4, nC, n[2]),
			'--md-surface-low': toneColor(10, nC, n[2]),
			'--md-surface-container': toneColor(12, nC, n[2]),
			'--md-surface-high': toneColor(17, nC, n[2]),
			'--md-surface-highest': toneColor(22, nC, n[2]),
			'--md-inverse-surface': toneColor(90, nC, n[2]),
			'--md-inverse-on-surface': toneColor(20, nC, n[2]),
			'--md-inverse-primary': toneColor(40, p[1], p[2]),
		};
	}

	return {
		'--md-primary': toneColor(40, p[1], p[2]),
		'--md-on-primary': toneColor(100, p[1], p[2]),
		'--md-primary-container': toneColor(90, p[1], p[2]),
		'--md-on-primary-container': toneColor(10, p[1], p[2]),
		'--md-secondary': toneColor(40, s[1], s[2]),
		'--md-on-secondary': toneColor(100, s[1], s[2]),
		'--md-secondary-container': toneColor(90, s[1], s[2]),
		'--md-on-secondary-container': toneColor(10, s[1], s[2]),
		'--md-tertiary': toneColor(40, te[1], te[2]),
		'--md-tertiary-container': toneColor(90, te[1], te[2]),
		'--md-on-tertiary-container': toneColor(10, te[1], te[2]),
		'--md-error': toneColor(40, e[1], e[2]),
		'--md-on-error': toneColor(100, e[1], e[2]),
		'--md-error-container': toneColor(90, e[1], e[2]),
		'--md-on-error-container': toneColor(10, e[1], e[2]),
		'--md-surface': toneColor(98, nC, n[2]),
		'--md-on-surface': toneColor(10, nC, n[2]),
		'--md-on-surface-variant': toneColor(30, nvC, nv[2]),
		'--md-outline': toneColor(50, nvC, nv[2]),
		'--md-outline-variant': toneColor(80, nvC, nv[2]),
		'--md-surface-lowest': toneColor(100, nC, n[2]),
		'--md-surface-low': toneColor(96, nC, n[2]),
		'--md-surface-container': toneColor(94, nC, n[2]),
		'--md-surface-high': toneColor(92, nC, n[2]),
		'--md-surface-highest': toneColor(90, nC, n[2]),
		'--md-inverse-surface': toneColor(20, nC, n[2]),
		'--md-inverse-on-surface': toneColor(95, nC, n[2]),
		'--md-inverse-primary': toneColor(80, p[1], p[2]),
	};
}

function parse(raw: string | null): Scheme | null {
	if (!raw) return null;
	try {
		const json = JSON.parse(raw);
		const colours = json.colours ?? json.colors ?? json;
		const normalized: Record<string, string> = {};
		const vars: Record<string, string> = {};
		for (const [key, value] of Object.entries(colours)) {
			const cleanKey = key.toLowerCase().replace(/[^a-z]/g, '');
			const hex = normalizeHex(value);
			if (!hex) continue;
			normalized[cleanKey] = hex;
			const cssVar = ROLE_TO_VAR[cleanKey];
			if (cssVar) vars[cssVar] = hex;
		}
		if (!vars['--md-primary'] || !vars['--md-surface']) return null;
		const mode = json.mode === 'light' || json.mode === 'dark' ? json.mode : null;
		const primaryKey = normalized.primarypalettekeycolor ?? vars['--md-primary'];
		const keys: PaletteKeys = {
			primary: primaryKey,
			secondary: normalized.secondarypalettekeycolor ?? vars['--md-secondary'] ?? primaryKey,
			tertiary: normalized.tertiarypalettekeycolor ?? vars['--md-tertiary'] ?? primaryKey,
			neutral: normalized.neutralpalettekeycolor ?? normalized.outline ?? vars['--md-surface'],
			neutralVariant:
				normalized.neutralvariantpalettekeycolor ??
				normalized.outline ??
				normalized.neutralpalettekeycolor ??
				primaryKey,
			error: normalized.errorpalettekeycolor ?? vars['--md-error'] ?? '#ba1a1a',
		};
		return { mode, vars, keys };
	} catch {
		return null;
	}
}

function readPref(): ThemePref {
	try {
		const stored = localStorage.getItem('theme');
		return stored === 'light' || stored === 'dark' ? stored : 'system';
	} catch {
		return 'system';
	}
}

/**
 * Sets the dark class and wallpaper colour variables.
 * - "System" follows the wallpaper scheme's light/dark mode.
 * - Explicit "Light" or "Dark" uses Caelestia's exact tokens when the scheme
 *   matches that mode, and derives a full Material 3 Light or Dark palette from
 *   the wallpaper's palette key colours when the modes differ — so wallpaper
 *   theming works seamlessly in Dark, Light, and System modes with crisp contrast.
 */
export function applyThemeWithScheme(pref: ThemePref) {
	const root = document.documentElement;
	let dark: boolean;
	if (pref === 'system') {
		let osDark = false;
		try { osDark = window.matchMedia('(prefers-color-scheme: dark)').matches; } catch { /* default light */ }
		dark = scheme?.mode ? scheme.mode === 'dark' : osDark;
	} else {
		dark = pref === 'dark';
	}
	root.classList.toggle('dark', dark);

	for (const cssVar of Object.values(ROLE_TO_VAR)) root.style.removeProperty(cssVar);
	if (!scheme) return;

	if (scheme.mode === null || (scheme.mode === 'dark') === dark) {
		for (const [cssVar, value] of Object.entries(scheme.vars)) root.style.setProperty(cssVar, value);
		// A tier missing from the scheme is derived from its surface, so the
		// built-in palette never mixes in with the wallpaper colours.
		for (const [cssVar, pct] of Object.entries(DERIVED_TIERS)) {
			if (!scheme.vars[cssVar]) {
				root.style.setProperty(cssVar, `color-mix(in srgb, var(--md-surface), var(--md-on-surface) ${pct}%)`);
			}
		}
	} else {
		const derived = deriveMaterialVars(scheme.keys, dark);
		for (const [cssVar, value] of Object.entries(derived)) root.style.setProperty(cssVar, value);
	}
}

export function _setSchemeRawForTest(raw: string | null) {
	lastRaw = raw;
	scheme = parse(raw);
}

function update(raw: string | null) {
	if (raw === lastRaw) return;
	lastRaw = raw;
	scheme = parse(raw);
	try {
		if (raw) localStorage.setItem(CACHE_KEY, raw); else localStorage.removeItem(CACHE_KEY);
	} catch { /* ignore */ }
	applyThemeWithScheme(readPref());
}

export function startWallpaperScheme() {
	// Apply the last known scheme right away so the first paint is already right.
	try { update(localStorage.getItem(CACHE_KEY)); } catch { /* ignore */ }

	const tick = async () => {
		try {
			update(await invoke<string | null>('get_wallpaper_scheme'));
		} catch { /* command unavailable: keep what we have */ }
	};
	void tick();
	setInterval(tick, POLL_MS);
}
