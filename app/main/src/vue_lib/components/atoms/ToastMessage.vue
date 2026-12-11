<script lang="ts" setup>
import { PropType } from 'vue';
import { ToastType } from '../../types';

defineProps({
	id: {
		type: Number,
		required: true,
	},
	type: {
		type: String as PropType<ToastType>,
		default: ToastType.Success,
	},
	message: {
		type: String,
		required: true,
	},
});
</script>

<template>
	<div class="snackbar" role="status" :data-type="type">
		<span class="snackbar-dot" aria-hidden="true" />
		<span>{{ message }}</span>
	</div>
</template>
