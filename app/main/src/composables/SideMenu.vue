<script setup lang="ts">
import type { TauriVM } from '../vue_lib/helper/ParamsHelper';
import FileList from './FileList.vue';

defineProps<{ vm: TauriVM }>();
const emit = defineEmits<{ invertVisibility: []; clearSending: []; chooseFiles: []; removeFile: [index: number] }>();
</script>

<template>
	<aside class="share-sidebar no-scrollbar" aria-label="File selection and visibility">
		<section class="selection-panel" :class="{ 'is-dragging': vm.isDragHovering }">
			<div class="selection-heading">
				<div class="selection-icon shape-flower" aria-hidden="true">
					<svg width="23" height="23" viewBox="0 0 24 24">
						<path d="M5 12v6a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-6M12 15V4m-4 4 4-4 4 4" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" />
					</svg>
				</div>
				<div class="min-w-0">
					<h2>Send files</h2>
					<p v-if="vm.outboundPayload" class="selection-count">{{ vm.outboundPayload.Files.length }} selected</p>
				</div>
			</div>
			<div class="selection-controls">
				<button type="button" class="share-button fab" @click="emit('chooseFiles')">
					<svg width="24" height="24" viewBox="0 0 24 24" aria-hidden="true"><path d="M12 5v14M5 12h14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" /></svg>
					{{ vm.outboundPayload ? 'Change files' : 'Choose files' }}
				</button>
				<button v-if="vm.outboundPayload" type="button" class="share-button" @click="emit('clearSending')">Clear selection</button>
			</div>
			<FileList v-if="vm.outboundPayload" :files="vm.outboundPayload.Files" removable @remove="emit('removeFile', $event)" />
			<p v-else class="selection-hint">Drop files here or press <kbd>Ctrl+V</kbd> to paste.</p>
		</section>

		<section class="visibility-panel">
			<div class="min-w-0">
				<h2>Receive files</h2>
				<p class="visibility-detail">{{ vm.visibility === 'Temporarily' ? 'Visible temporarily' : vm.visibility === 'Invisible' ? 'Hidden from nearby devices' : 'Nearby devices can find this PC' }}</p>
				<p class="visibility-compact">{{ vm.visibility === 'Temporarily' ? 'Temporary' : vm.visibility === 'Invisible' ? 'Hidden' : 'Visible' }}</p>
			</div>
			<button
				type="button"
				role="switch"
				class="md-switch"
				aria-label="Visible to nearby devices"
				:aria-checked="vm.visibility !== 'Invisible'"
				:disabled="vm.visibility === 'Temporarily'"
				@click="emit('invertVisibility')" />
		</section>
	</aside>
</template>
