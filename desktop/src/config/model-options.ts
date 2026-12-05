/**
 * Model options. The option with default: true is the bundled default
 * (see desktop/BUNDLED_RESOURCES.md for bundled model path).
 */
export interface ModelOption {
  id: string;
  name: string;
  description: string;
  size: string;
  url: string;
  default: boolean;
}

export const MODEL_OPTIONS: ModelOption[] = [
  {
    id: 'llama-3.2-3b-instruct-q4_k_m',
    name: 'Standard Model',
    description: 'Default. Smaller and faster; good for most mental health conversations.',
    size: '~2.5GB',
    url: 'https://huggingface.co/bartowski/Llama-3.2-3B-Instruct-GGUF/resolve/5ab33fa94d1d04e903623ae72c95d1696f09f9e8/Llama-3.2-3B-Instruct-Q4_K_M.gguf',
    default: true,
  },
  {
    id: 'mistral-7b-instruct-v0.2-q4_k_m',
    name: 'Enhanced Model',
    description: 'Best for complex mental health discussions. Strong reasoning; larger download.',
    size: '~4.4GB',
    url: 'https://huggingface.co/TheBloke/Mistral-7B-Instruct-v0.2-GGUF/resolve/3a6fbf4a41a1d52e415a4958cde6856d34b2db93/mistral-7b-instruct-v0.2.Q4_K_M.gguf',
    default: false,
  },
];

export const getDefaultModel = (): ModelOption => {
  return MODEL_OPTIONS.find(m => m.default) || MODEL_OPTIONS[0];
};
