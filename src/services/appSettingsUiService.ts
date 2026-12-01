import { showToast } from '../modules/toast.js';
import type { ApiProvider, ThinkingLevel } from '../types/app.js';
import { loadApiKey, saveApiKey } from './credentialService.js';
import { fetchModelNames } from './modelService.js';
import {
    DEFAULT_LM_STUDIO_MODEL_OPTIONS,
    runtimeViewStateStore,
} from './runtimeViewStateStore.js';
import {
    API_KEY_PROVIDERS,
    DEFAULT_GOOGLE_MODEL,
    DEFAULT_LM_STUDIO_MODEL,
    DEFAULT_UNSLOTH_MODEL,
    CEREBRAS_MODELS,
    GOOGLE_MODELS,
    MODEL_LIST_PROVIDERS,
    OPENCODE_GO_MODELS,
    ZEN_FREE_MODELS,
    ZEN_MODELS,
    getProviderBase,
    getProviderModel,
    readSavedAppSettings,
    saveApiSettings,
} from './settingsService.js';

interface AppSettingsControllerOptions {
    getProvider: () => ApiProvider;
}

export interface AppSettingsController {
    persistApiKey: () => Promise<void>;
    refreshModels: () => Promise<void>;
    saveSettings: () => Promise<void>;
    setProviderUI: (skipModelFetch?: boolean, options?: { persistSettings?: boolean }) => Promise<void>;
    updateApiBase: (apiBase: string) => void;
    updateApiKey: (apiKey: string) => void;
    updateModelName: (modelName: string) => void;
    updateThinkingLevel: (thinkingLevel: ThinkingLevel) => void;
    updateProvider: (provider: ApiProvider) => void;
}

export function createAppSettingsController({ getProvider }: AppSettingsControllerOptions): AppSettingsController {
    let providerRevision = 0;
    let modelRefreshRevision = 0;

    function getApiSettings() {
        return runtimeViewStateStore.getSnapshot().apiSettings;
    }

    function updateProvider(provider: ApiProvider) {
        providerRevision++;
        modelRefreshRevision++;
        const savedSettings = readSavedAppSettings();
        const modelName = getProviderModel(provider, savedSettings);
        runtimeViewStateStore.setApiSettings({
            provider,
            apiBase: getProviderBase(provider, savedSettings),
            apiKey: '',
            showApiKey: API_KEY_PROVIDERS.has(provider),
            modelName,
            modelOptions: modelName ? [modelName] : [],
            apiStatus: '',
            isRefreshingModels: false,
        });
    }

    function updateApiBase(apiBase: string) {
        runtimeViewStateStore.setApiSettings({ apiBase });
    }

    function updateApiKey(apiKey: string) {
        const provider = getProvider();
        if (provider !== 'Zen') {
            runtimeViewStateStore.setApiSettings({ apiKey });
            return;
        }

        const currentModel = getApiSettings().modelName;
        const modelOptions = apiKey.trim() ? ZEN_MODELS : ZEN_FREE_MODELS;
        runtimeViewStateStore.setApiSettings({
            apiKey,
            modelOptions,
            modelName: modelOptions.includes(currentModel) ? currentModel : modelOptions[0],
        });
    }

    function updateModelName(modelName: string) {
        runtimeViewStateStore.setApiSettings({ modelName });
    }

    function updateThinkingLevel(thinkingLevel: ThinkingLevel) {
        runtimeViewStateStore.setApiSettings({ thinkingLevel });
    }

    async function persistApiKey() {
        try {
            const provider = getProvider();
            if (!API_KEY_PROVIDERS.has(provider)) return;
            const { apiKey } = getApiSettings();
            const revision = providerRevision;
            const savedKey = await saveApiKey(provider, apiKey);
            if (revision !== providerRevision || getApiSettings().apiKey !== apiKey) return;
            runtimeViewStateStore.setApiSettings({ apiKey: savedKey });

            if (savedKey) {
                showToast(`${provider} API Key saved to Windows Credential Manager.`, 'success');
            } else {
                showToast(`${provider} API Key removed from Windows Credential Manager.`, 'info');
            }
        } catch (e) {
            console.error('[Frontend] API Key save failed:', e);
            showToast('Failed to update Windows Credential Manager: ' + e, 'error');
        }
    }

    async function refreshModels() {
        const revision = ++modelRefreshRevision;
        const { apiBase, apiKey, provider } = getApiSettings();
        try {
            console.log('[Frontend] Refreshing models...');
            runtimeViewStateStore.setApiSettings({
                apiStatus: '⏳ Syncing...',
                isRefreshingModels: true,
            });

            const models = await fetchModelNames(apiBase, apiKey, provider);
            if (revision !== modelRefreshRevision) return;
            const { modelName: currentModel } = getApiSettings();
            const isKeylessZen = provider === 'Zen' && !apiKey.trim();
            let availableModels = models;
            if (isKeylessZen) {
                availableModels = models.filter(model => ZEN_FREE_MODELS.includes(model));
                if (availableModels.length === 0) {
                    availableModels = ZEN_FREE_MODELS;
                }
            }

            if (availableModels.length > 0) {
                if (provider === 'OpenRouter' && currentModel && !availableModels.includes(currentModel)) {
                    availableModels = [currentModel, ...availableModels];
                }
                runtimeViewStateStore.setApiSettings({
                    modelOptions: availableModels,
                    modelName: availableModels.includes(currentModel) ? currentModel : availableModels[0],
                });
                console.log('[Frontend] Models updated.');
            }
        } catch (e) {
            console.warn('[Frontend] Model fetch failed', e);
            if (revision === modelRefreshRevision && provider === 'OpenRouter') {
                runtimeViewStateStore.setApiSettings({ apiStatus: '⚠️ Model refresh failed' });
            }
        } finally {
            if (revision === modelRefreshRevision) {
                runtimeViewStateStore.setApiSettings({ isRefreshingModels: false });
                setTimeout(() => {
                    if (revision === modelRefreshRevision) {
                        runtimeViewStateStore.setApiSettings({ apiStatus: '' });
                    }
                }, 3000);
            }
        }
    }

    async function saveSettings() {
        console.log('[Frontend] Saving settings...');
        const { apiBase, modelName, provider, thinkingLevel } = getApiSettings();
        saveApiSettings({
            provider,
            apiBase,
            modelName,
            thinkingLevel,
        });
    }

    async function setProviderUI(skipModelFetch = false, { persistSettings = true } = {}) {
        try {
            const provider = getProvider();
            const revision = providerRevision;
            console.log('[Frontend] Setting Provider UI for:', provider);
            const savedSettings = readSavedAppSettings();

            let loadedKey = '';
            if (API_KEY_PROVIDERS.has(provider)) {
                const { apiKey } = getApiSettings();
                try {
                    loadedKey = await loadApiKey(provider);
                } catch (e) {
                    console.error('[Frontend] API Key load failed:', e);
                }
                if (revision !== providerRevision) return;
                if (getApiSettings().apiKey !== apiKey) loadedKey = getApiSettings().apiKey;
            }

            if (provider === 'Google') {
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: loadedKey,
                    showApiKey: true,
                    modelOptions: GOOGLE_MODELS,
                    modelName: getProviderModel(provider, savedSettings) || DEFAULT_GOOGLE_MODEL,
                });
            } else if (provider === 'Ollama Cloud' || provider === 'OpenRouter') {
                const modelName = getProviderModel(provider, savedSettings);
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: loadedKey,
                    showApiKey: true,
                    modelOptions: modelName ? [modelName] : [],
                    modelName,
                });
            } else if (provider === 'OpenCode Go') {
                const savedOpenCodeGoModel = getProviderModel(provider, savedSettings);
                const modelName = savedOpenCodeGoModel || OPENCODE_GO_MODELS[0];
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: loadedKey,
                    showApiKey: true,
                    modelOptions: OPENCODE_GO_MODELS.includes(modelName)
                        ? OPENCODE_GO_MODELS
                        : [...OPENCODE_GO_MODELS, modelName],
                    modelName,
                });
            } else if (provider === 'Zen') {
                const savedZenModel = getProviderModel(provider, savedSettings);
                const zenModels = loadedKey.trim() ? ZEN_MODELS : ZEN_FREE_MODELS;
                const modelName = zenModels.includes(savedZenModel) ? savedZenModel : zenModels[0];
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: loadedKey,
                    showApiKey: true,
                    modelOptions: loadedKey.trim()
                        ? (ZEN_MODELS.includes(modelName) ? ZEN_MODELS : [...ZEN_MODELS, modelName])
                        : ZEN_FREE_MODELS,
                    modelName,
                });
            } else if (provider === 'Cerebras') {
                const savedCerebrasModel = getProviderModel(provider, savedSettings);
                const modelName = savedCerebrasModel || CEREBRAS_MODELS[0];
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: loadedKey,
                    showApiKey: true,
                    modelOptions: CEREBRAS_MODELS.includes(modelName)
                        ? CEREBRAS_MODELS
                        : [...CEREBRAS_MODELS, modelName],
                    modelName,
                });
            } else if (provider === 'Unsloth Desktop') {
                const savedUnslothModel = getProviderModel(provider, savedSettings);
                const modelName = savedUnslothModel || DEFAULT_UNSLOTH_MODEL;
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: loadedKey,
                    showApiKey: true,
                    modelOptions: modelName ? [modelName] : [],
                    modelName,
                });
            } else if (provider === 'Ollama') {
                const savedOllamaModel = getProviderModel(provider, savedSettings);
                const modelName = savedOllamaModel || '';
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: '',
                    showApiKey: false,
                    modelOptions: modelName ? [modelName] : [],
                    modelName,
                });
            } else {
                const savedLMModel = getProviderModel(provider, savedSettings);
                const modelName = savedLMModel || DEFAULT_LM_STUDIO_MODEL;
                runtimeViewStateStore.setApiSettings({
                    provider,
                    apiBase: getProviderBase(provider, savedSettings),
                    apiKey: '',
                    showApiKey: false,
                    modelOptions: DEFAULT_LM_STUDIO_MODEL_OPTIONS.includes(modelName)
                        ? DEFAULT_LM_STUDIO_MODEL_OPTIONS
                        : [...DEFAULT_LM_STUDIO_MODEL_OPTIONS, modelName],
                    modelName,
                });
            }

            if (!skipModelFetch && MODEL_LIST_PROVIDERS.has(provider)) {
                await refreshModels();
            }
            if (persistSettings && revision === providerRevision) {
                await saveSettings();
            }
        } catch (e) {
            console.error('[Frontend] Error in setProviderUI:', e);
        }
    }

    return {
        persistApiKey,
        refreshModels,
        saveSettings,
        setProviderUI,
        updateApiBase,
        updateApiKey,
        updateModelName,
        updateThinkingLevel,
        updateProvider,
    };
}
