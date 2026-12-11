<script setup lang="ts">
import { computed } from 'vue';
import { useToastStore } from '../../stores/useToastStore';
import ToastMessage from '../atoms/ToastMessage.vue';

const store = useToastStore();
const toasts = computed(() => store.toasts);

function removeToast(id: number) {
	store.removeToast(id);
}
</script>

<template>
	<div class="snackbar-stack">
		<ToastMessage
			v-for="toast in toasts"
			:id="toast.id"
			:key="toast.id"
			:message="toast.message"
			:type="toast.type"
			@remove="removeToast" />
	</div>
</template>
