import unittest

from intelligence.aliases import AliasMap, split_key
from intelligence.aliases import load_registry


class AliasTests(unittest.TestCase):
    def setUp(self):
        self.registry = load_registry()
        self.aliases = AliasMap.load()

    def test_alias_map_covers_registry_models(self):
        # нет сирот: каждый ключ карты существует в реестре
        self.assertEqual(self.aliases.orphans(self.registry), [])
        # нет пробелов: каждая модель из coverage_required имеет AA slug
        self.assertEqual(self.aliases.coverage_gaps(), [])

    def test_split_key_handles_slash_inside_model_id(self):
        self.assertEqual(split_key("mixlayer/qwen/qwen3.5-4b-free"),
                         ("mixlayer", "qwen/qwen3.5-4b-free"))
        self.assertEqual(split_key("cloudflare-ai/@cf/meta/llama-3.1-8b-instruct-fp8"),
                         ("cloudflare-ai", "@cf/meta/llama-3.1-8b-instruct-fp8"))

    def test_resolve_returns_slug_or_none(self):
        self.assertEqual(
            self.aliases.resolve_aa("opencode-free", "deepseek-v4.1-flash-free"),
            "deepseek-v4.1-flash",
        )
        self.assertIsNone(self.aliases.resolve_aa("opencode-free", "no-such-model"))

    def test_registry_is_not_empty(self):
        self.assertGreater(len(self.registry), 100)


if __name__ == "__main__":
    unittest.main()
