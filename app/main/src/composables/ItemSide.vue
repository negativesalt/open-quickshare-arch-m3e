<script setup lang="ts">
import type { DisplayedItem } from '../vue_lib';

import { computed } from 'vue';

const props = defineProps<{ item: DisplayedItem }>();

// Each kind of device gets its own Expressive shape.
const shape = computed(() => {
	const st = props.item.state ?? '';
	if (st === 'Finished') return 'shape-sunny';
	if (['Cancelled', 'Rejected', 'Disconnected'].includes(st)) return 'shape-pentagon';
	if (props.item.deviceType === 'Phone') return 'shape-cookie';
	if (props.item.deviceType === 'Tablet') return 'shape-clover';
	return 'shape-square';
});
</script>

<template>
	<span class="device-icon" :class="[shape, { 'is-complete': item.state === 'Finished', 'is-failed': ['Cancelled', 'Rejected', 'Disconnected'].includes(item.state ?? '') }]" aria-hidden="true">
		<svg width="22" height="22" viewBox="0 0 24 24" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" style="fill: none">
			<path v-if="item.state === 'Finished'" d="m5 12 4.5 4.5L19 7" />
			<rect v-else-if="item.deviceType === 'Phone'" x="7" y="3" width="10" height="18" rx="2" />
			<rect v-else-if="item.deviceType === 'Tablet'" x="4" y="4" width="16" height="16" rx="2" />
			<path v-else d="M4 18h16m-14-3h12a1 1 0 0 0 1-1V6a1 1 0 0 0-1-1H6a1 1 0 0 0-1 1v8a1 1 0 0 0 1 1Z" />
		</svg>
	</span>
</template>
