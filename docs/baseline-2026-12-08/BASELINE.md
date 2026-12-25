# Baseline 2026-12-08 (M0)

## Команды
```sh
git rev-parse HEAD
git status --short
sh scripts/ci/check.sh
curl -s http://127.0.0.1:8084/v1/models
```

## Выводы
1450a938f232d6335649d0c478a24d1cf2d35d81
check.sh: EXIT=0 (зелёный, 2026-12-08)
{
    "data": [
        {
            "id": "inkling-2-mini",
            "object": "model",
            "created": 1796742733,
            "owned_by": "llama-swap",
            "meta": {
                "llamaswap": {
                    "type": "model"
                }
            },
            "status": {
                "value": "unloaded"
            }
        },
        {
            "id": "inkling-2-mini-long",
            "object": "model",
            "created": 1796742733,
            "owned_by": "llama-swap",
            "meta": {
                "llamaswap": {
                    "type": "model"
                }
            },
            "status": {
                "value": "unloaded"
            }
        },
        {
            "id": "qwen4-iq2s",
            "object": "model",
            "created": 1796742733,
            "owned_by": "llama-swap",
            "meta": {
                "llamaswap": {
                    "type": "model"
                }
            },
            "status": {
                "value": "unloaded"
            }
        },
        {
            "id": "qwen4-iq2s-256k",
            "object": "model",
            "created": 1796742733,
            "owned_by": "llama-swap",
            "architecture": {
                "input_modalities": [
                    "text",
                    "image",
                    "video"
                ],
                "modality": "text+image+video->text",
                "output_modalities": [
                    "text"
                ]
            },
            "capabilities": {
                "function_calling": true,
                "vision": true
            },
            "supported_parameters": [
                "tools",
                "tool_choice"
            ],
            "context_length": 262144,
            "context_window": 262144,
            "meta": {
                "llamaswap": {
                    "type": "model",
                    "upstream": "llama-server"
                },
                "n_ctx": 262144
            },
            "status": {
                "value": "loaded"
            }
        },
        {
            "id": "qwen4-iq2xs",
            "object": "model",
            "created": 1796742733,
            "owned_by": "llama-swap",
            "meta": {
                "llamaswap": {
                    "type": "model"
                }
            },
            "status": {
                "value": "unloaded"
            }
        }
    ],
    "object": "list"
}
