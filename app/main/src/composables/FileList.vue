<script setup lang="ts">
import { computed, ref } from 'vue';
import type { TransferFile } from '@martichou/core_lib/bindings/TransferMetadata';

const props = defineProps<{
	files: string[];
	fileStates?: TransferFile[];
	cancellable?: boolean;
	removable?: boolean;
}>();
const emit = defineEmits<{ cancel: [id: string]; remove: [index: number] }>();
const expanded = ref(false);
const rows = computed<(Pick<TransferFile, 'id' | 'name'> & { state?: TransferFile['state'] })[]>(() => props.fileStates?.length
	? props.fileStates
	: props.files.map((path, index) => ({ id: String(index), name: path.split('/').pop() || path })));
const selectedRow = computed(() => rows.value.length === 1 ? rows.value[0] : undefined);

function canCancel(row: { state?: string }) {
	return props.cancellable && row.state === 'Pending';
}
</script>

<template>
	<div v-if="selectedRow" class="file-row single-file">
		<span class="file-single truncate" :title="selectedRow.name">{{ selectedRow.name }}</span>
		<span v-if="selectedRow.state === 'Cancelled'" class="file-row-state">Cancelled</span>
		<button v-if="canCancel(selectedRow)" type="button" class="file-action"
			:aria-label="'Cancel ' + selectedRow.name" @click="emit('cancel', selectedRow.id)">Cancel file</button>
		<button v-if="removable" type="button" class="file-action" :aria-label="'Remove ' + selectedRow.name" @click="emit('remove', 0)">Remove</button>
	</div>
	<details v-else-if="rows.length > 1" class="file-list" @toggle="expanded = ($event.currentTarget as HTMLDetailsElement).open">
		<summary>
			<span>View {{ rows.length }} files</span>
			<svg width="16" height="16" viewBox="0 0 24 24" aria-hidden="true" fill="none">
				<path d="m6 9 6 6 6-6" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" />
			</svg>
		</summary>
		<p v-if="expanded && cancellable" class="file-cancel-note">Some devices stop the full transfer when a file is cancelled.</p>
		<ul v-if="expanded" class="file-list-scroll no-scrollbar" tabindex="0" aria-label="Files">
			<li v-for="(row, index) in rows" :key="row.id" class="file-row">
				<span class="truncate" :title="row.name">{{ row.name }}</span>
				<span v-if="row.state === 'Cancelled'" class="file-row-state">Cancelled</span>
				<button v-if="canCancel(row)" type="button" class="file-action" :aria-label="'Cancel ' + row.name"
					@click="emit('cancel', row.id)">Cancel file</button>
				<button v-if="removable" type="button" class="file-action" :aria-label="'Remove ' + row.name"
					@click="emit('remove', index)">Remove</button>
			</li>
		</ul>
	</details>
</template>
