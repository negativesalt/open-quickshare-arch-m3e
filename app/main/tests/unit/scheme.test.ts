import { describe, it, expect, beforeEach } from 'vitest';
import { applyThemeWithScheme, _setSchemeRawForTest } from '../../src/vue_lib/scheme';

const SAMPLE_DARK_CAELESTIA = JSON.stringify({
	name: 'dynamic',
	mode: 'dark',
	colours: {
		surface: '020304',
		onSurface: 'e0e6ee',
		onSurfaceVariant: 'a6acb4',
		outline: '70767d',
		outlineVariant: '42494f',
		primary: 'aacae9',
		onPrimary: '23435c',
		primaryContainer: '365570',
		onPrimaryContainer: 'cee6ff',
		secondary: 'b8c8da',
		onSecondary: '334250',
		secondaryContainer: '2e3d4b',
		onSecondaryContainer: 'b1c1d2',
		tertiary: 'dbd9ff',
		tertiaryContainer: 'cccafb',
		onTertiaryContainer: '42426a',
		error: 'fa746f',
		onError: '490006',
		errorContainer: '871f21',
		onErrorContainer: 'ff9993',
		surfaceContainerLowest: '000000',
		surfaceContainerLow: '030507',
		surfaceContainer: '04070a',
		surfaceContainerHigh: '06090c',
		surfaceContainerHighest: '080b10',
		inverseSurface: 'f8f9fe',
		inverseOnSurface: '535559',
		inversePrimary: '43627d',
		primaryPaletteKeyColor: '5b7a96',
		secondaryPaletteKeyColor: '697989',
		tertiaryPaletteKeyColor: '74739e',
		neutralPaletteKeyColor: '75777b',
		neutralVariantPaletteKeyColor: '72787f',
		errorPaletteKeyColor: 'c84f4c',
	},
});

function relLuminance(hex: string): number {
	const c = hex.replace('#', '');
	const ch = [0, 2, 4].map((i) => {
		const v = parseInt(c.slice(i, i + 2), 16) / 255;
		return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
	});
	return 0.2126 * ch[0] + 0.7152 * ch[1] + 0.0722 * ch[2];
}

function contrastRatio(a: string, b: string): number {
	const l1 = relLuminance(a);
	const l2 = relLuminance(b);
	return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

function setupMockDom() {
	const props = new Map<string, string>();
	const classes = new Set<string>();
	(globalThis as unknown as { document: unknown }).document = {
		documentElement: {
			classList: {
				toggle(name: string, force?: boolean) {
					if (force === undefined) {
						if (classes.has(name)) classes.delete(name);
						else classes.add(name);
					} else if (force) {
						classes.add(name);
					} else {
						classes.delete(name);
					}
					return classes.has(name);
				},
				contains(name: string) {
					return classes.has(name);
				},
			},
			style: {
				setProperty(k: string, v: string) {
					props.set(k, v);
				},
				removeProperty(k: string) {
					props.delete(k);
				},
				getPropertyValue(k: string) {
					return props.get(k) ?? '';
				},
			},
		},
	};
	return { props, classes };
}

describe('wallpaper scheme across dark, light, and system modes', () => {
	let props: Map<string, string>;
	let classes: Set<string>;

	beforeEach(() => {
		const mock = setupMockDom();
		props = mock.props;
		classes = mock.classes;
		_setSchemeRawForTest(SAMPLE_DARK_CAELESTIA);
	});

	it('uses exact Caelestia dark colours when pref is dark or system', () => {
		applyThemeWithScheme('dark');
		expect(classes.has('dark')).toBe(true);
		expect(props.get('--md-primary')).toBe('#aacae9');
		expect(props.get('--md-surface')).toBe('#020304');

		applyThemeWithScheme('system');
		expect(classes.has('dark')).toBe(true);
		expect(props.get('--md-primary')).toBe('#aacae9');
	});

	it('derives a high-contrast Material 3 Light wallpaper palette when scheme is dark and pref is light', () => {
		applyThemeWithScheme('light');
		expect(classes.has('dark')).toBe(false);

		const surface = props.get('--md-surface')!;
		const onSurface = props.get('--md-on-surface')!;
		const primary = props.get('--md-primary')!;
		const onPrimary = props.get('--md-on-primary')!;
		const primaryContainer = props.get('--md-primary-container')!;
		const onPrimaryContainer = props.get('--md-on-primary-container')!;

		expect(surface).toMatch(/^#[0-9a-f]{6}$/);
		expect(relLuminance(surface)).toBeGreaterThan(0.85);
		expect(relLuminance(onSurface)).toBeLessThan(0.05);
		expect(primary).not.toBe('#aacae9');
		expect(contrastRatio(onSurface, surface)).toBeGreaterThan(10);
		expect(contrastRatio(onPrimary, primary)).toBeGreaterThan(4.5);
		expect(contrastRatio(primary, surface)).toBeGreaterThan(4.5);
		expect(contrastRatio(onPrimaryContainer, primaryContainer)).toBeGreaterThan(7);
	});

	it('derives a high-contrast Material 3 Dark wallpaper palette when scheme is light and pref is dark', () => {
		const lightJson = JSON.parse(SAMPLE_DARK_CAELESTIA);
		lightJson.mode = 'light';
		_setSchemeRawForTest(JSON.stringify(lightJson));

		applyThemeWithScheme('dark');
		expect(classes.has('dark')).toBe(true);

		const surface = props.get('--md-surface')!;
		const onSurface = props.get('--md-on-surface')!;
		const primary = props.get('--md-primary')!;
		const onPrimary = props.get('--md-on-primary')!;

		expect(relLuminance(surface)).toBeLessThan(0.05);
		expect(relLuminance(onSurface)).toBeGreaterThan(0.6);
		expect(contrastRatio(onSurface, surface)).toBeGreaterThan(10);
		expect(contrastRatio(onPrimary, primary)).toBeGreaterThan(4.5);
		expect(contrastRatio(primary, surface)).toBeGreaterThan(4.5);
	});
});
