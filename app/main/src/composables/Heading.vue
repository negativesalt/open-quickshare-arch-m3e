<script setup lang="ts">
import type { TauriVM } from '../vue_lib/helper/ParamsHelper';

defineProps<{ vm: TauriVM; openUrl: (url: string) => void }>();
const emit = defineEmits<{ openSettings: [] }>();
</script>

<template>
	<header class="share-header">
		<div class="share-brand">
			<img src="/icon.png" alt="" width="40" height="40" />
			<div class="min-w-0">
				<h1>Open QuickShare</h1>
				<p v-if="vm.hostname" class="truncate" :title="vm.hostname">This device · {{ vm.hostname }}</p>
			</div>
		</div>
		<div class="header-actions">
			<button v-if="vm.new_version" class="share-button tonal update-button" type="button" @click="openUrl('https://github.com/ignotusbucius/open-quickshare/releases/latest')">Update available</button>
			<button class="icon-button tonal settings-button" type="button" aria-label="Settings" title="Settings" @click="emit('openSettings')">
				<svg width="22" height="22" viewBox="0 0 24 24" aria-hidden="true">
					<path fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" d="M4 7h16M4 17h16M8 4v6m8 4v6" />
					<circle cx="8" cy="7" r="2" fill="currentColor" /><circle cx="16" cy="17" r="2" fill="currentColor" />
				</svg>
			</button>
		</div>
	</header>
</template>
