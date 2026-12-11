import { invoke } from '@tauri-apps/api/core';

// Follows the Caelestia shell colour scheme (generated from the wallpaper), so
// this app changes together with the rest of the desktop.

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

type Scheme = { mode: 'light' | 'dark' | null; vars: Record<string, string> };

let scheme: Scheme | null = null;
let lastRaw: string | null = null;

function parse(raw: string | null): Scheme | null {
	if (!raw) return null;
	try {
		const json = JSON.parse(raw);
		const colours = json.colours ?? json.colors ?? json;
		const vars: Record<string, string> = {};
		for (const [key, value] of Object.entries(colours)) {
			const cssVar = ROLE_TO_VAR[key.toLowerCase().replace(/[^a-z]/g, '')];
			if (cssVar && typeof value === 'string' && /^#?[0-9a-f]{6}$/i.test(value)) {
				vars[cssVar] = value.startsWith('#') ? value : `#${value}`;
			}
		}
		if (!vars['--md-primary'] || !vars['--md-surface']) return null;
		const mode = json.mode === 'light' || json.mode === 'dark' ? json.mode : null;
		return { mode, vars };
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
 * Sets the dark class and the colour variables. "System" follows the wallpaper
 * scheme's light/dark mode; an explicit light/dark choice only uses the
 * wallpaper colours when it matches the scheme's mode (otherwise the built-in
 * palette is used, so text never ends up unreadable).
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
	if (scheme && (scheme.mode === null || (scheme.mode === 'dark') === dark)) {
		for (const [cssVar, value] of Object.entries(scheme.vars)) root.style.setProperty(cssVar, value);
		// A tier missing from the scheme is derived from its surface, so the
		// built-in palette never mixes in with the wallpaper colours.
		for (const [cssVar, pct] of Object.entries(DERIVED_TIERS)) {
			if (!scheme.vars[cssVar]) root.style.setProperty(cssVar, `color-mix(in srgb, var(--md-surface), var(--md-on-surface) ${pct}%)`);
		}
	}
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
