<template>
	<div class="share-shell">
		<ToastNotification />
		<SettingsModal :vm="vm" @close="settingsOpen = false" />
		<Heading :vm="vm" :open-url="openUrl" @open-settings="settingsOpen = true" />

		<div class="share-layout">
			<SideMenu :vm="vm" @choose-files="chooseFiles" @remove-file="removeSelectedFile" @invert-visibility="invertVisibility(vm)" @clear-sending="clearSending(vm)" />

			<main class="share-main no-scrollbar" aria-label="Devices and transfers">
				<section v-if="activeTransfers.length" class="share-section" aria-label="Active transfers">
					<div class="section-heading"><h2>Transfers</h2></div>
					<TransferCard
						v-for="item in activeTransfers" :key="item.id"
						v-model:trust-device="alwaysAccept[item.id]"
						:item="item" :speed="rates[item.id]?.speed" :can-retry="canRetry(item)"
						:handshake-drop="handshakeDrops.has(item.id)" :accepting="consentSent.has(item.id)"
						@accept="acceptTransfer(item)" @decline="sendCmd(vm, item.id, 'RejectTransfer')" @cancel="sendCmd(vm, item.id, 'CancelTransfer')" @cancel-file="cancelFile(item.id, $event)"
						@retry="retrySend(item)" @clear="removeRequest(vm, item.id)" @open="openUrl" @copy="writeToClipboard" />
				</section>

				<section v-if="outboundPayload && !sendingOutbound" class="share-section" aria-label="Nearby devices">
					<div class="section-heading">
						<div>
							<h2>Nearby devices</h2>
							<p v-if="devices.length">Choose where to send your files.</p>
						</div>
					</div>
					<div v-if="devices.length" class="device-list">
						<button
							v-for="item in devices" :key="item.id" type="button" class="share-card device-card"
							:disabled="!!connectingId"
							@click="sendTo(item.id)">
							<ItemSide :item="item" />
							<span class="device-name">
								<strong class="truncate" :title="item.name">{{ item.name }}</strong>
								<span>{{ item.connecting ? 'Connecting…' : item.deviceType === 'Unknown' ? 'Nearby device' : item.deviceType }}</span>
							</span>
							<span v-if="!item.connecting" class="device-send" aria-hidden="true">
								<svg width="19" height="19" viewBox="0 0 24 24"><path d="M5 12h14m-6-6 6 6-6 6" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" /></svg>
							</span>
						</button>
					</div>
					<ContentStatus v-else :searching="true" :hidden="false" />
				</section>

				<ContentStatus v-else-if="!activeTransfers.length && !pastTransfers.length" :searching="false" :hidden="visibility === 'Invisible'" />

				<section v-if="pastTransfers.length" class="share-section" aria-label="Recent transfers">
					<div class="section-heading"><h2>Recent transfers</h2></div>
					<TransferCard
						v-for="item in pastTransfers" :key="item.id"
						:item="item" :can-retry="canRetry(item)"
						:handshake-drop="handshakeDrops.has(item.id)" :accepting="false"
						@retry="retrySend(item)" @clear="removeRequest(vm, item.id)" @open="openUrl" @copy="writeToClipboard" />
				</section>
			</main>
		</div>
	</div>
</template>

<script lang="ts">
import { ref, nextTick } from 'vue'
import { UnlistenFn, listen } from '@tauri-apps/api/event'
import { invoke } from '@tauri-apps/api/core'
import { getVersion } from '@tauri-apps/api/app';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { getStore } from "@tauri-apps/plugin-store";
import { isPermissionGranted, requestPermission } from '@tauri-apps/plugin-notification';
import { disable, enable } from '@tauri-apps/plugin-autostart';
import { open as tauriDialog } from '@tauri-apps/plugin-dialog';

import { ChannelMessage } from '@martichou/core_lib/bindings/ChannelMessage';
import { EndpointInfo } from '@martichou/core_lib/bindings/EndpointInfo';
import { OutboundPayload } from '@martichou/core_lib/bindings/OutboundPayload';
import { Visibility } from '@martichou/core_lib/bindings/Visibility';
import type { OutboundAttempt } from '../vue_lib/helper/ParamsHelper';

import { ToastNotification, ToDelete, autostartKey, numberToVisibility, terminalStates, DisplayedItem, useToastStore, opt, ToastType, utils } from '../vue_lib';

import SettingsModal from '../composables/SettingsModal.vue';
import Heading from '../composables/Heading.vue';
import SideMenu from '../composables/SideMenu.vue';
import ContentStatus from '../composables/ContentStatus.vue';
import ItemSide from '../composables/ItemSide.vue';
import TransferCard from '../composables/TransferCard.vue';

export default {
	name: "HomePage",

	components: {
		ToastNotification,
		SettingsModal,
		Heading,
		SideMenu,
		ContentStatus,
		ItemSide,
		TransferCard,
	},

	async setup() {
		const store = (await getStore(".settings.json"))!;
		const toastStore = useToastStore();

		const dialogOpen = tauriDialog;

		return {
			store,
			toastStore,
			invoke,
			getVersion,
			enable,
			disable,
			dialogOpen,
			...utils
		};
	},

	data() {
		return {
			isAppInForeground: false,
			discoveryRunning: ref(false),
			isDragHovering: ref(false),
			pasteInFlight: ref(false),

			requests: ref<ChannelMessage[]>([]),
			endpointsInfo: ref<EndpointInfo[]>([]),
			toDelete: ref<ToDelete[]>([]),
			handshakeDrops: new Set<string>(),
			alwaysAccept: {} as Record<string, boolean>,
			consentSent: new Set<string>(),
			rates: {} as Record<string, { t: number; bytes: number; speed: number }>,
			outboundPayload: ref<OutboundPayload | undefined>(),
			outboundAttempts: new Map<string, OutboundAttempt>(),

			// eslint-disable-next-line no-undef
			unlisten: Array<UnlistenFn>(),

			version: opt<string>(),

			autostart: ref<boolean>(true),
			realclose: ref<boolean>(false),
			startminimized: ref<boolean>(false),
			filemanagerMenu: ref<boolean>(true),
			visibility: ref<Visibility>('Visible'),
			downloadPath: ref<string | undefined>(),

			hostname: ref<string>(),
			theme: ref<'light' | 'dark' | 'system'>('system'),
			connectingId: opt<string>(),

			settingsOpen: ref<boolean>(false),

			new_version: opt<string>(),
		};
	},

	mounted: function () {
		nextTick(async () => {
			this.getTheme(this);
			await this.getDeviceName(this);
			this.version = await getVersion();

			await this.getVisibility(this);

			if (!await this.store.has(autostartKey)) {
				await this.setAutoStart(this, true);
			} else {
				await this.applyAutoStart(this);
			}

			await this.getRealclose(this);
			await this.getStartMinimized(this);
			await this.getFileManagerMenu(this);
			await this.getDownloadPath(this);

			// Check permission for notification
			if (!await isPermissionGranted()) {
				await requestPermission();
			}

			this.unlisten.push(
				await listen('rs2js_visibility', (event) => {
					// The tray toggle changed visibility; keep the UI in sync.
					const v = numberToVisibility[event.payload as number];
					if (v) this.visibility = v;
				})
			);

			this.unlisten.push(
				await listen('rs2js_channelmessage', async (event) => {
					const cm = event.payload as ChannelMessage;
					// The transfer now has a real state; the endpoint's
					// "Connecting…" placeholder is done.
					if (this.connectingId === cm.id) this.connectingId = null;
					const idx = this.requests.findIndex((el) => el.id === cm.id);

					if (cm.state === "Disconnected") {
						// A disconnect after the offer and before payload transfer can
						// happen over either transport.
						const prevState = idx !== -1 ? this.requests.at(idx)?.state : undefined;
						if (cm.rtype === 'Outbound' && prevState === 'SentIntroduction') {
							this.handshakeDrops.add(cm.id);
						}
						// A Wi-Fi endpoint that failed to connect is a stale mDNS
						// card (the device left the network) — remove it so it can't
						// be clicked again; the live BLE card stays.
						const eidx = this.endpointsInfo.findIndex((e) => e.id === cm.id && !e.ble_addr);
						if (eidx !== -1) this.endpointsInfo.splice(eidx, 1);
						this.toDelete.push({
							id: cm.id,
							triggered: new Date().getTime()
						});
					} else {
						this.handshakeDrops.delete(cm.id);
					}

					// Transfer-speed bookkeeping (EMA) for the progress card.
					const ack = cm.meta?.ack_bytes as number | undefined;
					if (ack !== undefined && ['SendingFiles', 'ReceivingFiles'].includes(cm.state ?? '')) {
						const now = Date.now();
						const r = this.rates[cm.id];
						if (!r) {
							this.rates[cm.id] = { t: now, bytes: ack, speed: 0 };
						} else if (now - r.t >= 250 && ack >= r.bytes) {
							const inst = (ack - r.bytes) / ((now - r.t) / 1000);
							this.rates[cm.id] = { t: now, bytes: ack, speed: r.speed > 0 ? r.speed * 0.7 + inst * 0.3 : inst };
						}
					}
					if (cm.state && terminalStates.includes(cm.state)) {
						delete this.rates[cm.id];
						this.consentSent.delete(cm.id);
						delete this.alwaysAccept[cm.id];
					}

					// Desktop notification when a transfer lands and the window
					// isn't focused (tray / background use).
					if (cm.state === 'Finished' && cm.rtype === 'Inbound' && !document.hasFocus()) {
						if (await isPermissionGranted()) {
							const what = cm.meta?.files?.length
								? `Received ${cm.meta.files.length} file(s)`
								: 'Received text';
							// Via Rust so it carries our app name and icon (the
							// plugin's would show up as "rquickshare").
							await invoke('notify', {
								title: 'Open QuickShare',
								body: `${what} from ${cm.meta?.source?.name ?? 'a nearby device'}`,
							});
						}
					}

					// TODO - Automatically open || copy to clipboard + toast

					if (idx !== -1) {
						const prev = this.requests.at(idx);
						// Update the existing message at index 'idx'
						this.requests.splice(idx, 1, {
							...cm,
							state: cm.state ?? prev!.state,
							meta: cm.meta ?? prev!.meta,
						});
					} else {
						// Push the new message if not found
						this.requests.push(cm);
					}
					if (cm.rtype === 'Outbound' && cm.state === 'Finished') {
						this.outboundAttempts.delete(cm.id);
						await utils.stopDiscoveryIfIdle(this.vm);
					}

					return;
				})
			);

			this.unlisten.push(
				await listen('rs2js_endpointinfo', (event) => {
					const ei = event.payload as EndpointInfo;
					const idx = this.endpointsInfo.findIndex((el) => el.id === ei.id);

					if (!ei.present) {
						if (idx !== -1) {
							this.endpointsInfo.splice(idx, 1);
						}

						return;
					}

					if (idx !== -1) {
						this.endpointsInfo.splice(idx, 1, ei);
					} else {
						this.endpointsInfo.push(ei);
					}
				})
			);

			this.unlisten.push(
				await listen('visibility_updated', async () => {
					console.log("Visibility changed");
					await this.getVisibility(this);
				})
			);

			// "Send via Quick Share" from the file manager (`--send <files>`):
			// collect files queued before the UI was up, and later requests.
			this.unlisten.push(await listen('rs2js_send_files', () => this.collectPendingSend()));
			await this.collectPendingSend();

			this.unlisten.push(
				await getCurrentWindow().onDragDropEvent(async (event) => {
					if (event.payload.type === 'over') {
						this.isDragHovering = true;
					} else if (event.payload.type === 'drop') {
						this.isDragHovering = false;
						await this.selectFiles(event.payload.paths);
					} else {
						this.isDragHovering = false;
					}
				})
			);

			// Paste-to-share: Ctrl/Cmd+V and Ctrl+Shift+V share the clipboard
			// (files as-is, text as a generated .txt). WebKitGTK never fires a
			// 'paste' event outside editable elements, so listen for the key.
			const onPasteKey = (e: KeyboardEvent) => {
				if (this.settingsOpen || !(e.ctrlKey || e.metaKey) || e.altKey || (e.key !== 'v' && e.key !== 'V') || e.repeat) return;
				const el = document.activeElement;
				if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || (el as HTMLElement).isContentEditable)) return;
				e.preventDefault();
				this.pasteFromClipboard();
			};
			window.addEventListener('keydown', onPasteKey);
			this.unlisten.push(() => window.removeEventListener('keydown', onPasteKey));

			await this.getLatestVersion(this);
		});
	},

	unmounted: function() {
		this.unlisten.forEach((el) => el());
	},

	computed: {
		vm() {
			return this;
		},
		displayedItems(): Array<DisplayedItem> {
			return this._displayedItems(this);
		},
		devices(): Array<DisplayedItem> {
			return this.displayedItems.filter((item) => item.endpoint);
		},
		activeTransfers(): Array<DisplayedItem> {
			return this.displayedItems.filter((item) => !item.endpoint && !!item.state && !terminalStates.includes(item.state));
		},
		pastTransfers(): Array<DisplayedItem> {
			return this.displayedItems.filter((item) => !item.endpoint && !!item.state && terminalStates.includes(item.state)).reverse();
		},
		sendingOutbound(): boolean {
			return utils.hasActiveOutbound(this);
		},
	},

	methods: {
		async selectFiles(files: string[]) {
			if (!files.length) return;
			this.outboundPayload = { Files: files };
			if (!this.discoveryRunning) {
				try {
					await invoke('start_discovery');
					this.discoveryRunning = true;
				} catch {
					this.toastStore.addToast('Could not look for nearby devices. Choose the files again to retry.', ToastType.Error);
				}
			}
		},
		async removeSelectedFile(index: number) {
			const selected = this.outboundPayload?.Files;
			if (!selected || index < 0 || index >= selected.length) return;
			const files = selected.filter((_, fileIndex) => fileIndex !== index);
			if (files.length) this.outboundPayload = { Files: files };
			else await utils.clearSending(this.vm);
		},
		async cancelFile(transferId: string, payloadId: string) {
			try {
				await utils.sendCmd(this.vm, transferId, 'CancelFile', payloadId);
			} catch {
				this.toastStore.addToast('Could not cancel that file.', ToastType.Error);
			}
		},
		async chooseFiles() {
			try {
				const picked = await tauriDialog({ title: 'Choose files to send', directory: false, multiple: true });
				if (picked === null) return;
				const files = (Array.isArray(picked) ? picked : [picked]) as (string | { path: string })[];
				await this.selectFiles(files.map((file) => typeof file === 'string' ? file : file.path));
			} catch {
				this.toastStore.addToast('Could not open the file picker.', ToastType.Error);
			}
		},
		async sendTo(id: string, payload?: OutboundPayload, retryId?: string) {
			try {
				await utils.sendInfo(this.vm, id, payload ?? this.outboundPayload, retryId);
			} catch (error) {
				this.toastStore.addToast(typeof error === 'string' ? error : 'Could not start the transfer.', ToastType.Error);
			}
		},
		collectPendingSend: async function() {
			const files = await invoke('take_pending_send') as string[] | null;
			if (files === null) return;
			if (files.length === 0) {
				this.toastStore.addToast("Only files can be sent — folders were skipped", ToastType.Error);
				return;
			}
			await this.selectFiles(files);
		},
		pasteFromClipboard: async function() {
			if (this.pasteInFlight) return;
			this.pasteInFlight = true;
			try {
				const res = await invoke('resolve_paste') as { paths: string[], is_text: boolean };
				await this.selectFiles(res.paths);
			} catch (e) {
				this.toastStore.addToast(typeof e === 'string' ? e : "Nothing shareable in clipboard", ToastType.Error);
				console.error("Paste failed", e);
			} finally {
				this.pasteInFlight = false;
			}
		},
		writeToClipboard: async function(text: string) {
			try {
				// Rust side: GTK clipboard first so it works on Wayland without XWayland.
				await invoke('copy_text', { text });
				this.toastStore.addToast("Copied to clipboard", ToastType.Success);
			} catch (e) {
				this.toastStore.addToast(typeof e === 'string' ? e : "Unknown error while copying text", ToastType.Error);
				console.error("Error copying text", e);
			}
		},
		openUrl: async function(url: string) {
			// The toast doubles as proof the click handler fired — a launch
			// problem after this point shows up in the backend log.
			this.toastStore.addToast("Opening…", ToastType.Info);
			try {
				// Direct xdg-open via a Rust command — the shell plugin's open()
				// silently rejects without a configured scope.
				await invoke('open_path', { path: url });
			} catch (e) {
				this.toastStore.addToast(typeof e === 'string' ? e : "Couldn't open that", ToastType.Error);
				console.error("Error opening URL", e);
			}
		},
		dirOf: function(p: string): string {
			const i = p.lastIndexOf('/');
			return i > 0 ? p.substring(0, i) : p;
		},
		acceptTransfer: async function(item: DisplayedItem) {
			if (this.consentSent.has(item.id)) return;
			const trustDevice = this.alwaysAccept[item.id];
			this.consentSent.add(item.id);
			try {
				await utils.sendCmd(this.vm, item.id, 'AcceptTransfer');
			} catch {
				this.consentSent.delete(item.id);
				this.toastStore.addToast('Could not accept the transfer. Try again.', ToastType.Error);
				return;
			}
			if (trustDevice && item.name && item.name !== 'Unknown') {
				try {
					await utils.addTrusted(this.vm, item.name);
					this.toastStore.addToast(`Will auto-accept future transfers from ${item.name}`, ToastType.Info);
				} catch {
					this.toastStore.addToast('Could not save this device as trusted.', ToastType.Error);
				}
			}
		},
		canRetry: function(item: DisplayedItem): boolean {
			return !!item.outbound && !this.sendingOutbound && !this.connectingId
				&& !!utils.retryEndpoint(this.vm, item.id);
		},
		retrySend: async function(item: DisplayedItem) {
			if (!this.canRetry(item)) return;
			const target = utils.retryEndpoint(this.vm, item.id);
			const attempt = this.outboundAttempts.get(item.id);
			if (target && attempt) await this.sendTo(target.id, attempt.payload, item.id);
		},
	},
}
</script>
