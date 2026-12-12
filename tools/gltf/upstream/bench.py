"""Compare Blender's glTF operator with the native importer in the same process."""
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess

directory = Path(os.environ['BLENDER_SRC']) / 'tests/files/io_tests'
sources = sorted((directory / 'gltf/import').glob('*.gltf'))
assert len(sources) == 3
requests = []
for source in sources:
    settings = source.with_suffix('.json')
    options = json.loads(settings.read_text()) if settings.exists() else {}
    for i in range(11):
        for oracle in (i % 2 == 0, i % 2 != 0):
            requests.append(json.dumps({'scene': str(directory / 'empty.blend'),
                                        'import': str(source), 'options': options, 'oracle': oracle}))
result = subprocess.run([os.environ['BA_GLTF_WRITER']], text=True, input='\n'.join(requests) + '\n',
                        capture_output=True, check=True)
samples = re.findall(r'import (native|stock) ([\d.]+) ms', result.stderr)
assert len(samples) == len(requests), result.stderr
for i, source in enumerate(sources):
    times = samples[i * 22 + 2:(i + 1) * 22]
    native, stock = (median(float(t) for kind, t in times if kind == mode) for mode in ('native', 'stock'))
    print(f'{source.name}: native {native:.3f} ms, stock {stock:.3f} ms')
