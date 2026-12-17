"""CPU tests for the PERO service's extra readers (pero_readers.py; no torch, no GPU): pytest images/models/bne/tests"""
import os, sys
import pytest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import pero_readers as pr

BASE_ID = 'pero_base_model'
yes = lambda p: True


def test_empty_spec_is_no_readers():
    assert pr.parse('', BASE_ID, yes) == {} and pr.parse(None, BASE_ID, yes) == {} and pr.parse(' , ', BASE_ID, yes) == {}


def test_parse_ids_and_paths():
    assert pr.parse(' es = /m/es.pt ,fr=/m/fr.pt', BASE_ID, yes) == {'es': '/m/es.pt', 'fr': '/m/fr.pt'}


@pytest.mark.parametrize('spec, msg', [
    ('es', 'is not id=path'),
    ('=/m/es.pt', 'empty id or path'),
    ('es=', 'empty id or path'),
    ('base=/m/es.pt', 'reserved for the base reader'),
    (f'{BASE_ID}=/m/es.pt', 'reserved for the base reader'),
    ('es=/m/a.pt,es=/m/b.pt', 'appears twice'),
])
def test_bad_specs_fail_with_one_line(spec, msg):
    with pytest.raises(pr.ReaderSpecError) as e:
        pr.parse(spec, BASE_ID, yes)
    assert msg in str(e.value) and '\n' not in str(e.value)


def test_missing_file_fails_with_one_line():
    with pytest.raises(pr.ReaderSpecError) as e:
        pr.parse('es=/nonexistent/es.pt', BASE_ID)
    assert 'no file /nonexistent/es.pt' in str(e.value) and '\n' not in str(e.value)


@pytest.mark.parametrize('header', [None, '', '  ', 'base', BASE_ID, f' {BASE_ID} '])
def test_no_header_base_and_base_name_are_the_base_reader(header):
    assert pr.resolve(header, ['es'], BASE_ID) == pr.BASE


def test_named_and_unknown_readers():
    assert pr.resolve('es', ['es'], BASE_ID) == 'es' and pr.resolve(' es ', ['es'], BASE_ID) == 'es'
    assert pr.resolve('fr', ['es'], BASE_ID) is None
    err = pr.unknown_error('fr', ['es'], BASE_ID)['error']
    assert "'fr'" in err and 'es' in err and BASE_ID in err


def test_health_has_readers_only_when_configured():
    assert pr.health_fields([], BASE_ID, False) == {}
    assert pr.health_fields(['es'], BASE_ID, True) == {'readers': sorted([BASE_ID, 'es'])}


def test_model_dir_unset_is_the_default():
    assert pr.model_dir({'PRINTAIC_ROOT': '/data'}) == '/data/models/pero/pero_eu_cz_print_newspapers_2022-09-26'
    assert pr.model_dir({'PRINTAIC_ROOT': '/data', 'PERO_MODEL_DIR': ' '}) == '/data/models/pero/pero_eu_cz_print_newspapers_2022-09-26'


@pytest.mark.parametrize('value', ['/m/pero/new-model', '/m/pero/new-model/', '/m/pero/new-model//', ' /m/pero/new-model/ '])
def test_model_dir_set_names_the_base_reader(value):
    md = pr.model_dir({'PRINTAIC_ROOT': '/data', 'PERO_MODEL_DIR': value})
    assert md == '/m/pero/new-model' and os.path.basename(md) == 'new-model'
