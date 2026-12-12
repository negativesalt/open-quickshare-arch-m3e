<script setup lang="ts">
import { ref, watch } from 'vue';
import { utils, useToastStore, ToastType } from '../vue_lib';
import type { TauriVM } from '../vue_lib/helper/ParamsHelper';

const props = defineProps<{ vm: TauriVM }>();
const emit = defineEmits<{ close: [] }>();
const dialog = ref<HTMLDialogElement>();
const trusted = ref<string[]>([]);
const toastStore = useToastStore();

watch(() => props.vm.settingsOpen, async (isOpen) => {
	if (isOpen) {
		dialog.value?.showModal();
		trusted.value = await utils.getTrusted(props.vm);
	} else {
		dialog.value?.close();
	}
}, { flush: 'post' });

async function dropTrusted(name: string) {
	trusted.value = await utils.removeTrusted(props.vm, name);
}

async function toggleFileManagerMenu() {
	const enable = !props.vm.filemanagerMenu;
	try {
		await utils.setFileManagerMenu(props.vm, enable);
		toastStore.addToast(enable ? 'Added to file manager menus' : 'Removed from file manager menus', ToastType.Success);
	} catch (error) {
		toastStore.addToast(typeof error === 'string' ? error : 'Could not update file manager menus.', ToastType.Error);
	}
}

async function openDownloadPicker() {
	const folder = await props.vm.dialogOpen({ title: 'Choose where to save received files', directory: true, multiple: false });
	if (typeof folder === 'string') await utils.setDownloadPath(props.vm, folder);
}
</script>

<template>
	<dialog ref="dialog" class="share-settings" aria-labelledby="settings-title" @close="emit('close')">
		<div class="settings-layout">
			<header class="settings-heading">
				<h2 id="settings-title">Settings</h2>
				<button type="button" class="icon-button" autofocus aria-label="Close" title="Close" @click="dialog?.close()">
					<svg width="24" height="24" viewBox="0 0 24 24" aria-hidden="true"><path d="m6 6 12 12M18 6 6 18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" /></svg>
				</button>
			</header>
			<div class="settings-body no-scrollbar" tabindex="0" aria-label="Settings options">
				<div class="settings-row">
					<label class="grid">
						<span class="section-label">Device name</span>
						<input type="text" class="settings-input" :value="vm.hostname" @change="utils.setDeviceName(vm, ($event.target as HTMLInputElement).value)" />
						<span class="setting-detail">Shown to nearby devices.</span>
					</label>
				</div>
				<div class="settings-row">
					<p class="section-label">Appearance</p>
					<div class="segmented" role="group" aria-label="Appearance">
						<button v-for="theme in (['system', 'light', 'dark'] as const)" :key="theme"
							type="button" class="segment" :aria-pressed="vm.theme === theme"
							@click="utils.setTheme(vm, theme)">
							<svg v-if="vm.theme === theme" width="18" height="18" viewBox="0 0 24 24" aria-hidden="true"><path d="m5 12 4.5 4.5L19 7" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" /></svg>
							{{ theme }}
						</button>
					</div>
				</div>
				<div class="settings-row">
					<p class="section-label">Trusted devices</p>
					<p class="setting-detail">Their transfers are accepted automatically.</p>
					<div v-for="name in trusted" :key="name" class="flex items-center justify-between gap-2 mt-2">
						<span class="truncate text-sm" :title="name">{{ name }}</span>
						<button type="button" class="share-button quiet" :aria-label="'Remove ' + name" @click="dropTrusted(name)">Remove</button>
					</div>
					<p v-if="!trusted.length" class="setting-detail mt-1">No trusted devices yet.</p>
				</div>
				<div class="settings-row">
					<label class="flex cursor-pointer items-center justify-between gap-4">
						<span><span class="label-text">Launch at sign-in</span><span class="setting-detail">Start QuickShare when you sign in.</span></span>
						<input type="checkbox" role="switch" class="md-switch" :checked="vm.autostart" @change="utils.setAutoStart(vm, ($event.target as HTMLInputElement).checked)" />
					</label>
				</div>
				<div class="settings-row">
					<label class="flex cursor-pointer items-center justify-between gap-4">
						<span><span class="label-text">Keep running on close</span><span class="setting-detail">Closing the window keeps sharing active in the tray.</span></span>
						<input type="checkbox" role="switch" class="md-switch" :checked="!vm.realclose" @change="utils.setRealClose(vm, !($event.target as HTMLInputElement).checked)" />
					</label>
				</div>
				<div class="settings-row">
					<label class="flex cursor-pointer items-center justify-between gap-4">
						<span><span class="label-text">Start minimized</span><span class="setting-detail">Open in the tray when the app starts.</span></span>
						<input type="checkbox" role="switch" class="md-switch" :checked="vm.startminimized" @change="utils.setStartMinimized(vm, ($event.target as HTMLInputElement).checked)" />
					</label>
				</div>
				<div class="settings-row">
					<label class="flex cursor-pointer items-center justify-between gap-4">
						<span><span class="label-text">File manager menu</span><span class="setting-detail">Add “Send via Quick Share” in Dolphin and Nautilus.</span></span>
						<input type="checkbox" role="switch" class="md-switch" :checked="vm.filemanagerMenu" @change="toggleFileManagerMenu" />
					</label>
				</div>
				<div class="settings-row flex items-center justify-between gap-3">
					<div class="flex-1 min-w-0">
						<p class="label-text">Download folder</p>
						<p class="setting-detail truncate" :title="vm.downloadPath">{{ vm.downloadPath ?? 'System Downloads folder' }}</p>
					</div>
					<button type="button" class="share-button tonal shrink-0" @click="openDownloadPicker">Change folder</button>
				</div>
				<p v-if="vm.version" class="settings-version">Version {{ vm.version }}</p>
			</div>
		</div>
	</dialog>
</template>
