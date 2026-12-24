"""Тесты слоя интеллекта. Запуск из корня репозитория:

    python3 -m unittest discover -s scripts/intelligence/tests -t scripts -p 'test_*.py'

Сети нет: только фикстуры и in-memory SQLite.
"""

import sys
from pathlib import Path

_SCRIPTS = Path(__file__).resolve().parents[2]
if str(_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS))
