<script setup lang="ts">
import { computed } from 'vue';
import { terminalStates, utils, type DisplayedItem } from '../vue_lib';
import FileList from './FileList.vue';
import ItemSide from './ItemSide.vue';

const props = defineProps<{
	item: DisplayedItem;
	speed?: number;
	canRetry: boolean;
	handshakeDrop: boolean;
	accepting: boolean;
}>();

const trustDevice = defineModel<boolean>('trustDevice');
const emit = defineEmits<{
	accept: [];
	decline: [];
	cancel: [];
	cancelFile: [payloadId: string];
	retry: [];
	clear: [];
	open: [path: string];
	copy: [text: string];
}>();

const status = computed(() => {
	if (props.item.connecting) return 'Connecting…';
	switch (props.item.state) {
		case 'WaitingForUserConsent': return 'Incoming transfer';
		case 'SentIntroduction': return 'Waiting for device to accept';
		case 'SendingFiles': return 'Sending';
		case 'ReceivingFiles': return 'Receiving';
		case 'Finished': return props.item.outbound ? 'Sent' : 'Received';
		case 'Cancelled': return 'Transfer cancelled';
		case 'Rejected': return onlyEmpty.value ? 'No files to send' : 'Transfer declined';
		case 'Disconnected': return 'Connection lost';
		default: return 'Connecting…';
	}
});

const tone = computed(() => {
	const st = props.item.state;
	if (st === 'Finished') return 'done';
	if (st === 'Cancelled' || st === 'Rejected' || st === 'Disconnected') return 'failed';
	return 'active';
});
const waiting = computed(() => !terminal.value && !transferring.value && props.item.state !== 'WaitingForUserConsent');
const onlyEmpty = computed(() => !!props.item.skipped_empty_files && !props.item.files?.length);
const terminal = computed(() => !!props.item.state && terminalStates.includes(props.item.state));
const transferring = computed(() => props.item.state === 'SendingFiles' || props.item.state === 'ReceivingFiles');
const progress = computed(() => Math.round(utils.getProgress(props.item)));
const secondsLeft = computed(() => Math.max(1, Math.ceil(((props.item.total_bytes ?? 0) - (props.item.ack_bytes ?? 0)) / (props.speed || 1))));
</script>

<template>
	<article class="share-card transfer-card" :aria-label="`Transfer with ${item.name}`" :data-tone="tone">
		<div class="transfer-header">
			<ItemSide :item="item" />
			<div class="transfer-heading">
				<h3 class="truncate" :title="item.name">{{ item.name }}</h3>
				<p class="transfer-state" role="status">{{ status }}</p>
			</div>
			<div class="transfer-actions">
				<template v-if="item.state === 'WaitingForUserConsent'">
					<button type="button" class="share-button" :disabled="accepting" @click="emit('decline')">Decline</button>
					<button type="button" class="share-button primary" :disabled="accepting" @click="emit('accept')">{{ accepting ? 'Accepting…' : 'Accept' }}</button>
				</template>
				<button v-else-if="!terminal" type="button" class="share-button cancel-transfer" @click="emit('cancel')">Cancel</button>
				<template v-else-if="item.state === 'Finished'">
					<button v-if="item.text_type === 'Url' && item.text_payload" type="button" class="share-button tonal" @click="emit('open', item.text_payload)">Open link</button>
					<button v-if="item.saved_paths?.length === 1" type="button" class="share-button tonal" @click="emit('open', item.saved_paths[0])">Open file</button>
					<button v-if="item.destination && item.files?.length" type="button" class="share-button tonal" @click="emit('open', item.destination)">Open folder</button>
					<button v-if="item.text_type && item.text_payload" type="button" class="share-button" @click="emit('copy', item.text_payload)">Copy</button>
					<button type="button" class="share-button quiet" :disabled="item.connecting" @click="emit('clear')">Clear</button>
				</template>
				<template v-else>
					<button v-if="canRetry && !onlyEmpty" type="button" class="share-button" @click="emit('retry')">Retry</button>
					<button type="button" class="share-button quiet" :disabled="item.connecting" @click="emit('clear')">Clear</button>
				</template>
			</div>
		</div>
		<p v-if="item.pin_code && ['WaitingForUserConsent', 'SentUkeyClientInit', 'SentIntroduction'].includes(item.state ?? '')" class="transfer-note">
			Pairing code <strong class="pairing-code">{{ item.pin_code }}</strong>
		</p>

		<div v-if="waiting" class="wavy-progress indeterminate" role="progressbar" :aria-label="status"><span class="wavy-active" /></div>

		<div v-if="transferring && item.total_bytes" class="transfer-progress">
			<div class="transfer-metrics">
				<span>{{ utils.fmtBytes(item.ack_bytes ?? 0) }} of {{ utils.fmtBytes(item.total_bytes) }}</span>
				<span v-if="speed && speed > 1024">{{ utils.fmtBytes(speed) }}/s <template v-if="progress < 100">· {{ secondsLeft }}s left</template></span>
				<span class="transfer-percent">{{ progress }}%</span>
			</div>
			<div class="wavy-progress" role="progressbar" :aria-label="status" :aria-valuenow="progress" :style="{ '--p': progress }">
				<span class="wavy-active" />
				<span class="wavy-track" />
			</div>
		</div>

		<p v-if="item.skipped_empty_files" class="transfer-note">
			{{ item.skipped_empty_files === 1 ? '1 empty file stayed on this PC.' : `${item.skipped_empty_files} empty files stayed on this PC.` }}
		</p>
		<p v-if="onlyEmpty" class="transfer-note">Android Quick Share requires a file with content.</p>
		<p v-else-if="item.state === 'Disconnected' && handshakeDrop" class="transfer-note">The device disconnected before accepting the files.</p>
		<p v-if="item.state === 'Finished' && item.destination && item.files?.length" class="transfer-note truncate" :title="item.destination">Saved to {{ item.destination }}</p>
		<p v-if="item.text_payload || item.text_description" class="transfer-text no-scrollbar" tabindex="0">{{ item.text_payload || item.text_description }}</p>
		<FileList v-if="item.files?.length || item.file_states?.length"
			:files="item.files ?? []" :file-states="item.file_states" :cancellable="transferring"
			@cancel="emit('cancelFile', $event)" />
		<label v-if="item.state === 'WaitingForUserConsent'" class="trust-option">
			<input v-model="trustDevice" type="checkbox" class="md-check" />
			Always accept from this device
		</label>
	</article>
</template>
