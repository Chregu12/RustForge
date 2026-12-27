# Laravel 13 media provider contracts

The [Laravel 13 AI SDK](https://laravel.com/docs/13.x/ai-sdk#provider-support)
lists supported combinations of providers and media capabilities. RustForge
shares binary types and provider traits across those combinations.

| Provider | RustForge API | Formats and rollout |
| --- | --- | --- |
| OpenAI and compatible servers | `OpenAiProvider` implements `ImageProvider`, `ImageEditProvider`, `SpeechProvider` and `TranscriptionProvider`. | Image contracts use base64 results and multipart edits. Speech output and accepted audio uploads depend on the model. Groq transcription uses `GroqTranscriptionProvider` and a supported Whisper model. [Groq transcription API](https://console.groq.com/docs/speech-to-text) |
| Gemini | `GeminiProvider` implements images, prompt-based editing with inline sources, speech and transcription. | Native `generateContent` models. Requests select one image and can set an image size. The result must match the requested MIME type. For speech choose PCM or WAV explicitly. Supported 24 kHz mono PCM can be wrapped in WAV. Transcription uses inline audio understanding and may need application review. [Gemini images](https://ai.google.dev/gemini-api/docs/image-generation) · [Gemini speech](https://ai.google.dev/gemini-api/docs/speech-generation) · [Gemini audio](https://ai.google.dev/gemini-api/docs/audio) |
| Azure OpenAI | `AzureImageProvider::new(resource_origin, api_key)` implements images and shared multipart edits. | Azure Foundry `/openai/v1` image API with `api-version=preview`. The request model is the Azure deployment name. Select a deployment that returns base64 images, such as a GPT Image series deployment. [Azure Media API](https://learn.microsoft.com/en-us/azure/foundry/openai/reference-preview-latest) |
| xAI / Grok | `XaiImageProvider` implements JSON generation and single- or multi-image editing. | Select JPEG explicitly. Input sources are inline data URLs and output is base64. One to five sources supported for editing, with no separate mask. [Grok images API](https://docs.grok.com/developers/rest-api-reference/inference/images) · [Multi-image edit](https://docs.grok.com/developers/model-capabilities/images/multi-image-editing) |
| ElevenLabs | `ElevenLabsProvider` implements speech and transcription. | MP3, PCM and WAV speech through the existing adapter. Choose a voice ID and a model. Transcription uses a synchronous multipart upload. |
| Mistral | `MistralAudioProvider` implements Voxtral text-to-speech and multipart file transcription. | Speech returns base64 and accepts MP3, WAV, PCM, FLAC and Opus. Voxtral style tags belong in speech input. Structured context bias is outside the shared transcription request. [Mistral speech](https://docs.mistral.ai/studio/audio/text-to-speech/generate-speech) · [Mistral transcription](https://docs.mistral.ai/api/endpoint/audio/transcriptions) |
| OpenRouter | `OpenRouterMediaProvider` implements chat-based image generation and inline editing, plus compatible speech and transcription. | Select an image model and matching output MIME. Proxy image URLs are not fetched. Speech and transcription use the documented audio endpoints with model-dependent parameters. [OpenRouter images](https://openrouter.ai/docs/guides/overview/multimodal/image-generation) · [OpenRouter audio](https://openrouter.ai/blog/announcements/announcing-audio-apis/) |
| AWS Bedrock | Enable `bedrock-media` to use `BedrockImageProvider` with AWS credentials, including optional session tokens. | Titan Image Generator V1/V2 native `InvokeModel` with PNG output, variations and masked inpainting. Signatures use the AWS SigV4 crate. Other Bedrock model payloads, such as Stability or Nova Canvas, have separate schemas. [Titan model parameters](https://docs.aws.amazon.com/bedrock/latest/userguide/model-parameters-titan-image.html) |

Use `ImageEditRequest` for common edit input. The adapter decides whether to
serialize bytes as multipart upload or inline data. The original media, the
provider result, and any transcription stay under application ownership.
Unsupported request options fail before sending where the adapter can
determine availability. Providers still enforce their own model limits.

HTTPS uses RustForge's pure ML-KEM TLS 1.3 transport. The adapter disables
redirects and system proxies and reserves plaintext for loopback fixtures.
The framework caps encoded JSON responses at 48 MiB and decoded binary
payloads at 32 MiB. Inline edits and Gemini audio inputs are capped at 12 MiB,
and multipart audio input at 25 MiB. HTTP media errors preserve the status
without including provider response bodies.

The [new loopback contract tests](../extensions/rf-ai/tests/media_provider_http.rs)
verify authentication headers, native request bodies, edit inputs, WAV
wrapping, transcript handling and response limits. [OpenAI media fixtures](../extensions/rf-ai/tests/native_provider_http.rs)
and [the existing provider tests](../extensions/rf-ai/tests/provider_stream_http.rs)
cover OpenAI, ElevenLabs and related regressions. These tests run without live
provider accounts, production assets or billing.

## Hosted file search

[Laravel File Search](https://laravel.com/docs/13.x/ai-sdk#file-search)
covers OpenAI, Azure, Gemini and xAI. Bind a store or collection only after
the application has authenticated the user and authorized that resource ID.
Metadata filters narrow retrieval inside an authorized resource. Store and
document provider IDs are not credentials. Keep the registered inference and
management endpoints in trusted server configuration.

| Provider | RustForge workflow | Contract and boundaries |
| --- | --- | --- |
| Azure OpenAI | `OpenAiProvider::with_azure_endpoint` uses `api-key` against `/openai/v1`. Use the shared `OpenAiVectorStore` APIs to create a store, upload a file, attach it, read its indexing state, run exact metadata searches and get file citations with Responses. | The model is the Azure deployment name. Each handle searches one authorized store. Azure API and deployment capabilities determine which formats can be indexed. [Azure vector stores](https://learn.microsoft.com/en-us/rest/api/microsoft-foundry/azureopenai/vector_stores) · [Azure Responses](https://learn.microsoft.com/en-us/rest/api/microsoft-foundry/azureopenai/responses) |
| Gemini | `GeminiProvider::create_file_search_store` or `file_search_store` binds a store. `upload` starts resumable upload at the configured origin, `ingestion` polls a store-local operation, and `answer_filtered` uses the native Interactions file search tool with exact metadata predicates. | Upload session URLs must use the configured origin. The SDK accepts bounded PDF, plain text, Markdown, CSV and JSON documents, and scalar string or numeric upload metadata. File citations include document URIs as provider-returned data. The SDK does not fetch those URIs. [Google File Search](https://ai.google.dev/gemini-api/docs/file-search) |
| xAI / Grok | `XaiCollection` uploads with inference credentials and attaches, polls or detaches with a separately configured management key. `search_filtered` returns citeable file and chunk IDs. `answer` uses hosted `file_search` and accepts citations only for the bound collection. | Provision collections and define metadata field types before indexing. For filtered evidence use direct search. The hosted answer method does not offer provider-side metadata filters. No filtered request is retried as an unfiltered search. [Grok Collections](https://docs.grok.com/developers/files/collections/api) · [Direct search](https://docs.grok.com/developers/rest-api-reference/collections/search) · [Hosted citations](https://docs.grok.com/developers/tools/collections-search) |

File uploads are capped at 32 MiB and JSON search or operation responses at
8 MiB. Provider indexing remains asynchronous. The caller controls polling,
resource cleanup, access policy and indexing retries. Provider requests use
the shared pure ML-KEM HTTPS transport. The [loopback contract tests](../extensions/rf-ai/tests/file_search_provider_http.rs)
cover Azure filtering and citations, Gemini upload origin and store binding,
and distinct Grok inference and management credentials.
