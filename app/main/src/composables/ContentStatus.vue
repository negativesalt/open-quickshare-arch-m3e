<script setup lang="ts">
defineProps<{ searching: boolean; hidden: boolean }>();
</script>

<template>
	<div class="empty-panel">
		<div class="empty-icon" :class="{ searching }" aria-hidden="true">
			<span class="empty-shape shape-cookie" />
			<svg v-if="searching" class="empty-glyph" width="56" height="56" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round">
				<path class="arc" d="M8.5 15.5a5 5 0 0 1 0-7" /><path class="arc" d="M5.5 18.5a9.2 9.2 0 0 1 0-13" />
				<circle cx="14" cy="12" r="2.2" fill="currentColor" stroke="none" /><path class="arc" d="M18.5 8.5a5 5 0 0 1 0 7" /><path class="arc" d="M21.5 5.5a9.2 9.2 0 0 1 0 13" />
			</svg>
			<svg v-else-if="hidden" class="empty-glyph" width="56" height="56" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
				<path d="M3 12s3.5-6 9-6 9 6 9 6-3.5 6-9 6-9-6-9-6Z" /><circle cx="12" cy="12" r="2.6" /><path d="m4 4 16 16" />
			</svg>
			<svg v-else class="empty-glyph" width="56" height="56" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
				<path d="M12 4v10m-4-4 4 4 4-4" /><path d="M4.5 14.5V18a1.5 1.5 0 0 0 1.5 1.5h12a1.5 1.5 0 0 0 1.5-1.5v-3.5" />
			</svg>
		</div>
		<div>
			<h2>{{ searching ? 'Looking for nearby devices' : hidden ? 'This device is hidden' : 'Ready to receive' }}</h2>
			<p>{{ searching ? 'Open Quick Share on the receiving device and make it visible.' : hidden ? 'Turn on visibility to receive files from nearby devices.' : 'Incoming transfers will appear here.' }}</p>
		</div>
	</div>
</template>
