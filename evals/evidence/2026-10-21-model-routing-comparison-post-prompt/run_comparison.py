import hashlib, json, re, subprocess, time
from datetime import datetime, timezone
from pathlib import Path
root = Path(__file__).resolve().parents[3]
source = root / 'Commands.txt'
probe = root / 'target/debug/examples/local_model_probe'
output = Path(__file__).resolve().parent
wanted = {3, 42, 79, 100, 124, 151, 204, 219}
section = None
cases = []
for line in source.read_text().splitlines():
    if line.startswith('==='):
        section = line[4:].split(' ')[0]
    match = re.match(r'^(\d{3})\.\s+(.+)$', line.strip())
    if match and int(match.group(1)) in wanted:
        cases.append({'id': int(match.group(1)), 'section': section, 'prompt': match.group(2)})
models = ['sage-small:latest', 'sage-text-small:latest', 'llama3.2:3b']
manifest = {
    'created_at_utc': datetime.now(timezone.utc).isoformat(),
    'source_sha256': hashlib.sha256(source.read_bytes()).hexdigest(),
    'probe': str(probe),
    'probe_sha256': hashlib.sha256(probe.read_bytes()).hexdigest(),
    'models': models,
    'case_ids': [case['id'] for case in cases],
    'scope': 'post-prompt-change proposal comparison only; synthetic context; no actions executed',
}
(output / 'manifest.json').write_text(json.dumps(manifest, indent=2) + '\n')
results = output / 'results.jsonl'
results.write_text('')
for model in models:
    for case in cases:
        start = time.monotonic()
        try:
            result = subprocess.run([str(probe), case['prompt'], model], cwd=root, capture_output=True, text=True, timeout=90, check=False)
            stdout, stderr, code = result.stdout, result.stderr, result.returncode
        except subprocess.TimeoutExpired as exc:
            stdout = exc.stdout.decode(errors='replace') if isinstance(exc.stdout, bytes) else (exc.stdout or '')
            stderr = exc.stderr.decode(errors='replace') if isinstance(exc.stderr, bytes) else (exc.stderr or '')
            code = 124
        meta = re.search(r'elapsed_ms=(\d+) prompt_tokens=(\S+) output_tokens=(\S+) done_reason=(\S+)', stdout)
        marker = re.search(r'done_reason=[^\n]*\n', stdout)
        response = ''
        if marker:
            tail = stdout[marker.end():]
            response = re.split(r'\n(?:Parsed model turn:|Error:)', tail, maxsplit=1)[0].strip()
        row = {
            **case, 'model': model, 'return_code': code,
            'wall_ms': round((time.monotonic() - start) * 1000),
            'model_elapsed_ms': int(meta.group(1)) if meta else None,
            'prompt_tokens': meta.group(2) if meta else None,
            'output_tokens': meta.group(3) if meta else None,
            'done_reason': meta.group(4) if meta else None,
            'response': response, 'stdout': stdout, 'stderr': stderr,
        }
        with results.open('a') as stream:
            stream.write(json.dumps(row, ensure_ascii=False) + '\n')
        print(f"{model} {case['id']:03d} rc={code} model_ms={row['model_elapsed_ms']} prompt={row['prompt_tokens']}", flush=True)
