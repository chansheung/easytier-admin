<script setup lang="ts">
import { ref, onMounted, onUnmounted } from 'vue';
import { Button, InputText, Dialog, useToast } from 'primevue';
import { Api } from 'easytier-frontend-lib';
import { useI18n } from 'vue-i18n';

const { t } = useI18n();

const props = defineProps<{
    api?: InstanceType<typeof Api.ApiClient>;
}>();

interface SecretEntry {
    id: number;
    name: string;
    secret: string;
    created_by: string;
    is_active: boolean;
    expires_at: string | null;
    created_at: string;
}

const secrets = ref<SecretEntry[]>([]);
const showCreateDialog = ref(false);
const showIssuedDialog = ref(false);
const issuedSecret = ref('');
const newName = ref('');
const newVirtualIp = ref('');
const newHours = ref('24');
const loading = ref(false);
const toast = useToast();
let refreshTimer: ReturnType<typeof setInterval> | null = null;

const loadSecrets = async () => {
    loading.value = true;
    try {
        secrets.value = (await props.api?.list_secrets()) || [];
    } catch (e) {
        toast.add({ severity: 'error', summary: t('web.common.error'), detail: e, life: 3000 });
    } finally {
        loading.value = false;
    }
};

const createSecret = async () => {
    if (!newName.value) {
        toast.add({ severity: 'warn', summary: t('web.common.error'), detail: t('web.secrets.name_placeholder'), life: 2000 });
        return;
    }
    try {
        const created: any = await props.api?.create_secret(
            newName.value,
            newVirtualIp.value || '',
            Number(newHours.value),
        );
        newName.value = '';
        newVirtualIp.value = '';
        newHours.value = '24';
        showCreateDialog.value = false;
        issuedSecret.value = created?.secret || '';
        showIssuedDialog.value = true;
        await loadSecrets();
    } catch (e) {
        toast.add({ severity: 'error', summary: t('web.common.error'), detail: e, life: 3000 });
    } finally {
        loading.value = false;
    }
};

const deleteSecret = async (id: number) => {
    try {
        await props.api?.delete_secret(id);
        await loadSecrets();
        toast.add({ severity: 'success', summary: t('web.common.success'), life: 2000 });
    } catch (e) {
        toast.add({ severity: 'error', summary: t('web.common.error'), detail: e, life: 3000 });
    }
};

const isExpired = (entry: SecretEntry) => {
    if (!entry.expires_at) return false;
    return new Date(entry.expires_at).getTime() < Date.now();
};

const copyText = async (text: string) => {
    try {
        await navigator.clipboard.writeText(text);
        toast.add({ severity: 'success', summary: t('web.secrets.copy'), life: 1500 });
    } catch {
        // clipboard unavailable (e.g. non-secure context) - user copies manually
    }
};

onMounted(() => {
    loadSecrets();
    refreshTimer = setInterval(loadSecrets, 30000);
});

onUnmounted(() => {
    if (refreshTimer) clearInterval(refreshTimer);
});
</script>

<template>
    <div class="flex flex-col gap-4">
        <div class="flex justify-between items-center">
            <h1 class="text-xl font-bold">{{ t('web.secrets.title') }}</h1>
            <Button :label="t('web.secrets.add')" icon="pi pi-plus" @click="showCreateDialog = true" />
        </div>

        <div v-if="secrets.length === 0" class="text-center text-gray-500 py-8">
            {{ t('web.secrets.empty') }}
        </div>

        <div v-else class="overflow-x-auto">
            <table class="w-full border-collapse">
                <thead>
                    <tr class="bg-gray-100 dark:bg-gray-700">
                        <th class="p-3 text-left">{{ t('web.secrets.name') }}</th>
                        <th class="p-3 text-left">{{ t('web.secrets.secret') }}</th>
                        <th class="p-3 text-left">{{ t('web.secrets.expires_at') }}</th>
                        <th class="p-3 text-left">{{ t('web.secrets.is_active') }}</th>
                        <th class="p-3 text-left">{{ t('web.secrets.created_by') }}</th>
                        <th class="p-3 text-left">{{ t('web.secrets.actions') }}</th>
                    </tr>
                </thead>
                <tbody>
                    <tr v-for="entry in secrets" :key="entry.id"
                        class="border-b hover:bg-gray-50 dark:hover:bg-gray-800">
                        <td class="p-3 text-sm">{{ entry.name }}</td>
                        <td class="p-3 font-mono text-sm">
                            <span class="mr-2">{{ entry.secret }}</span>
                            <Button icon="pi pi-copy" text rounded size="small"
                                :title="t('web.secrets.copy')" @click="copyText(entry.secret)" />
                        </td>
                        <td class="p-3 text-sm">{{ entry.expires_at || '-' }}</td>
                        <td class="p-3 text-sm">
                            <span :class="entry.is_active && !isExpired(entry) ? 'text-green-600' : 'text-red-600'">
                                {{ entry.is_active && !isExpired(entry) ? t('web.secrets.active') : t('web.secrets.inactive') }}
                            </span>
                        </td>
                        <td class="p-3 text-sm">{{ entry.created_by }}</td>
                        <td class="p-3 text-sm">
                            <Button icon="pi pi-trash" severity="danger" text rounded
                                :title="t('web.secrets.delete')" @click="deleteSecret(entry.id)" />
                        </td>
                    </tr>
                </tbody>
            </table>
        </div>

        <Dialog v-model:visible="showCreateDialog" :header="t('web.secrets.add')" :modal="true" :closable="true">
            <div class="flex flex-col gap-4 p-4">
                <div>
                    <label class="block text-sm font-medium mb-1">{{ t('web.secrets.name') }}</label>
                    <InputText v-model="newName" class="w-full" :placeholder="t('web.secrets.name_placeholder')" />
                </div>
                <div>
                    <label class="block text-sm font-medium mb-1">{{ t('web.secrets.virtual_ip') }}</label>
                    <InputText v-model="newVirtualIp" class="w-full" :placeholder="t('web.secrets.ip_placeholder')" />
                </div>
                <div>
                    <label class="block text-sm font-medium mb-1">{{ t('web.secrets.max_use_hours') }}</label>
                    <InputText v-model="newHours" class="w-full" type="number" />
                </div>
                <div class="flex justify-end gap-2 mt-4">
                    <Button :label="t('web.common.cancel')" severity="secondary" @click="showCreateDialog = false" />
                    <Button :label="t('web.common.save')" :loading="loading" @click="createSecret" />
                </div>
            </div>
        </Dialog>

        <Dialog v-model:visible="showIssuedDialog" :header="t('web.secrets.issued')" :modal="true" :closable="true">
            <div class="flex flex-col gap-4 p-4 min-w-[28rem]">
                <div class="flex items-center gap-2">
                    <code class="flex-1 p-2 bg-gray-100 dark:bg-gray-700 rounded font-mono text-sm select-all">{{
                        issuedSecret }}</code>
                    <Button icon="pi pi-copy" @click="copyText(issuedSecret)" />
                </div>
                <p class="text-sm text-gray-500">{{ t('web.secrets.issued_hint') }}</p>
            </div>
        </Dialog>
    </div>
</template>
