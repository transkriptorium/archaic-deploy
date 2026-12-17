"""Extra line readers for the PERO service, selected per request (pure helpers, no torch: unit-tested in tests/test_pero_readers.py).

PERO_READERS="id=path[,id=path...]" names extra reader checkpoints (PERO TorchScript files sharing the base model's charset). A request picks
one with the header X-Reader: <id>. No header, "base" or the base model's directory name is the base reader.
"""
import os

BASE = 'base'
DEFAULT_MODEL = 'models/pero/pero_eu_cz_print_newspapers_2022-09-26'


def model_dir(environ):
    """The base model's directory: PERO_MODEL_DIR without trailing slashes (its name is the base reader's id), else the default under
    PRINTAIC_ROOT."""
    md = (environ.get('PERO_MODEL_DIR') or '').strip()
    return os.path.normpath(md) if md else environ['PRINTAIC_ROOT'] + '/' + DEFAULT_MODEL


class ReaderSpecError(ValueError):
    """A PERO_READERS value the service refuses to start with (the message is one line)."""


def parse(spec, base_id, exists=os.path.exists):
    """PERO_READERS value -> {id: path}. Raises ReaderSpecError for an entry without "=", an empty id or path, an id that would shadow the
    base reader ("base" or base_id), a duplicate id, or a path that does not exist."""
    out = {}
    for entry in filter(None, (x.strip() for x in (spec or '').split(','))):
        if '=' not in entry:
            raise ReaderSpecError(f'PERO_READERS: entry {entry!r} is not id=path')
        rid, path = (x.strip() for x in entry.split('=', 1))
        if not rid or not path:
            raise ReaderSpecError(f'PERO_READERS: entry {entry!r} has an empty id or path')
        if rid in (BASE, base_id):
            raise ReaderSpecError(f'PERO_READERS: id {rid!r} is reserved for the base reader')
        if rid in out:
            raise ReaderSpecError(f'PERO_READERS: id {rid!r} appears twice')
        if not exists(path):
            raise ReaderSpecError(f'PERO_READERS: {rid}: no file {path}')
        out[rid] = path
    return out


def resolve(header, extra_ids, base_id):
    """X-Reader header -> the reader id to use (BASE for the base reader), or None when it names no reader of this service."""
    rid = (header or '').strip()
    if rid in ('', BASE, base_id):
        return BASE
    return rid if rid in extra_ids else None


def unknown_error(header, extra_ids, base_id):
    """The 400 body for an unknown X-Reader."""
    return dict(error=f'unknown X-Reader {header.strip()!r}; this service has {sorted([base_id, *extra_ids])}')


def health_fields(extra_ids, base_id, configured):
    """Fields /health adds: none unless PERO_READERS is set (so an unconfigured service answers as before)."""
    return dict(readers=sorted([base_id, *extra_ids])) if configured else {}
