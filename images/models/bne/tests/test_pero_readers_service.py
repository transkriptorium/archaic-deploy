"""Live checks of a running PERO service's readers (skipped unless PERO_SERVICE_URL is set):
PERO_SERVICE_URL=http://host:port PERO_TEST_IMAGE=<page image> [PERO_READER_ID=<an extra reader id>] pytest images/models/bne/tests
Without PERO_READER_ID the service is expected to run without PERO_READERS (its /health then has no "readers")."""
import json, os, urllib.error, urllib.request
import pytest

URL, IMG, RID = os.environ.get('PERO_SERVICE_URL'), os.environ.get('PERO_TEST_IMAGE'), os.environ.get('PERO_READER_ID')
pytestmark = pytest.mark.skipif(not (URL and IMG), reason='needs PERO_SERVICE_URL and PERO_TEST_IMAGE')


def post(headers):
    req = urllib.request.Request(f'{URL}/page/v2', data=open(IMG, 'rb').read(), headers={'X-Page-Id': 'readers-test', **headers}, method='POST')
    try:
        with urllib.request.urlopen(req, timeout=600) as r: return r.status, r.read()
    except urllib.error.HTTPError as e: return e.code, e.read()


def strip_time(b):   # the v2 JSON's only per-request field
    j = json.loads(b); j['engine'].pop('processed_at', None); return j


def test_health():
    h = json.load(urllib.request.urlopen(f'{URL}/health', timeout=30))
    assert h['ok'] is True
    assert ('readers' in h) == bool(RID) and (not RID or RID in h['readers'])


def test_no_header_equals_base():
    s0, b0 = post({}); s1, b1 = post({'X-Reader': 'base'})
    assert s0 == s1 == 200 and strip_time(b0) == strip_time(b1)


@pytest.mark.skipif(not RID, reason='needs PERO_READER_ID')
def test_named_reader():
    s, b = post({'X-Reader': RID})
    assert s == 200 and json.loads(b)['engine']['model'] == RID


def test_unknown_reader_is_400_listing_ids():
    s, b = post({'X-Reader': 'no-such-reader'})
    err = json.loads(b)['error']
    assert s == 400 and 'no-such-reader' in err and (not RID or RID in err)
