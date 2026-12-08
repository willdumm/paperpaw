"""Contract mutations for metadata schema and resolved offsets."""
import copy
import importlib.util
from pathlib import Path
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location('metadata_generator', ROOT / 'tools/abi-gen.py')
GEN = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GEN)
from abi_layout import SCALARS
from abi_metadata import decode, encode


class MetadataSchemaTests(unittest.TestCase):
    def setUp(self):
        self.schema = GEN.load(ROOT / 'abi/abi.def')
        # These probes model metadata introduction before entry declarations existed.
        self.schema.pop('entry_contract', None)

    def test_offsets_are_resolved_and_in_trusted_lock(self):
        resolved = GEN.resolved_metadata(self.schema)
        self.assertEqual(resolved['prefix']['size'], 32)
        self.assertEqual([f['offset'] for f in resolved['prefix']['fields']],
                         [0, 4, 6, 8, 12, 14, 16, 18, 20, 24, 26, 28, 30])
        trusted = GEN.lock_record(self.schema)
        with patch.dict(SCALARS, {'u16': ('I', 4)}):
            with self.assertRaisesRegex(ValueError, 'emitted metadata'):
                GEN.check_lock(trusted, self.schema)

    def test_format_and_limits_are_frozen(self):
        for key, value in [('magic', 'OTHER'), ('byte_order', 'big'),
                           ('max_bytes', 4096), ('max_services', 33),
                           ('max_features', True), ('max_exports', 3)]:
            with self.subTest(key=key):
                candidate = copy.deepcopy(self.schema)
                candidate['metadata'][key] = value
                with self.assertRaises(ValueError):
                    GEN.validate(candidate)
        candidate = copy.deepcopy(self.schema)
        candidate['metadata']['max_bytes'] = 1024
        with self.assertRaisesRegex(ValueError, 'changed metadata'):
            GEN.compatible(self.schema, candidate)

    def test_layout_reordering_and_unknown_fields_fail(self):
        candidate = copy.deepcopy(self.schema)
        candidate['metadata']['prefix'].reverse()
        with self.assertRaises(ValueError):
            GEN.validate(candidate)
        candidate = copy.deepcopy(self.schema)
        candidate['metadata']['records']['export'][0]['padding'] = 0
        with self.assertRaises(ValueError):
            GEN.validate(candidate)

    def test_old_draft_lock_can_gain_metadata_but_not_in_released_minor(self):
        prior = copy.deepcopy(self.schema)
        del prior['metadata']
        GEN.check_lock(GEN.lock_record(prior, 0), self.schema)
        with self.assertRaisesRegex(ValueError, 'backdated metadata'):
            GEN.check_lock(GEN.lock_record(prior, 1), self.schema)

    def test_host_slot_removal_is_only_an_unpublished_format_transition(self):
        prior = copy.deepcopy(self.schema)
        prior['metadata']['format'] = 1
        prior['metadata']['max_exports'] = 2
        prior['metadata']['profiles'] = []
        prior['metadata']['exports'].append(dict(
            name='PAPERPAW_HOST', kind=2, size_source='pointer_bytes'))
        GEN.validate(prior)
        GEN.check_lock(GEN.lock_record(prior, 0), self.schema)
        with self.assertRaisesRegex(ValueError, 'backdated metadata format transition'):
            GEN.check_lock(GEN.lock_record(prior, 1), self.schema)
        candidate = copy.deepcopy(self.schema)
        candidate['minor'] = 2
        GEN.check_lock(GEN.lock_record(prior, 1), candidate)
        candidate['metadata']['max_bytes'] = 1024
        with self.assertRaisesRegex(ValueError, 'changed metadata encoding'):
            GEN.check_lock(GEN.lock_record(prior, 1), candidate)
        prior['metadata']['profiles'] = self.schema['metadata']['profiles']
        with self.assertRaisesRegex(ValueError, 'transition after target publication'):
            GEN.check_lock(GEN.lock_record(prior, 0), self.schema)

    def test_requirement_catalog_additions_obey_minor_floor(self):
        candidate = copy.deepcopy(self.schema)
        item = dict(key='test.feature', revision=1, since=1)
        candidate['metadata']['features'].append(item)
        with self.assertRaises(ValueError):
            GEN.check_lock(GEN.lock_record(self.schema, 1), candidate)
        candidate['minor'] = 2
        item['since'] = 2
        GEN.check_lock(GEN.lock_record(self.schema, 1), candidate)
        prior = copy.deepcopy(candidate)
        item['revision'] = 2
        with self.assertRaises(ValueError):
            GEN.check_lock(GEN.lock_record(prior), candidate)

    def test_a_released_service_gains_ops_by_its_next_revision(self):
        # #242: a frozen service schema appends ops under its next revision, and its
        # catalog entry moves to that revision; nothing else of either changes.
        schema = GEN.validate(GEN.with_services(GEN.load(ROOT / 'abi/abi.def'),
                                                ROOT / 'abi/services'))
        released = GEN.lock_record(schema, 1)
        grown = copy.deepcopy(schema)
        echo = next(s for s in grown['services'] if s['key'] == 'core.test-echo')
        entry = next(s for s in grown['metadata']['services'] if s['key'] == 'core.test-echo')
        echo['revision'] = 1
        echo['ops'].append(dict(copy.deepcopy(echo['ops'][0]), id=2, name='echo_again', since=1))
        entry['semantic_revision'] = 1
        GEN.check_lock(released, grown)
        changes = [
            lambda e: e.update(semantic_revision=0),
            lambda e: e.update(major=2),
            lambda e: e.update(since=2),
            lambda e: e.update(min_table_bytes=4),
        ]
        for index, change in enumerate(changes):
            candidate = copy.deepcopy(grown)
            change(next(s for s in candidate['metadata']['services']
                        if s['key'] == 'core.test-echo'))
            with self.subTest(index=index), self.assertRaises(ValueError):
                GEN.check_lock(released, candidate)
        removed = copy.deepcopy(grown)
        removed['metadata']['services'].pop()
        with self.assertRaises(ValueError):
            GEN.check_lock(released, removed)

    def test_data_services_have_revision_0_and_no_table(self):
        # PR #198: a data service's first version is semantic revision 0 and it
        # has no call table (min_table_bytes 0); a table has its size word.
        services = self.schema['metadata']['services']
        self.assertEqual(sorted(item['key'] for item in services),
                         ['core.crypto', 'core.device', 'core.document', 'core.files', 'core.library', 'core.lookup',
                          'core.net', 'core.plugin', 'core.plugin-usage', 'core.registry',
                          'core.secrets', 'core.sockets', 'core.test-echo', 'core.ui',
                          'core.usage', 'core.work', 'core.work-note'])
        # core.net is at revision 1: op 8 `identity` (secure servers).
        revisions = {'core.net': 1}
        for item in services:
            self.assertEqual((item['major'], item['semantic_revision'],
                              item['min_table_bytes'], item['since']),
                             (1, revisions.get(item['key'], 0), 0, 1))
        GEN.validate(self.schema)
        for bytes_ in (1, 2, 3):
            with self.subTest(min_table_bytes=bytes_):
                candidate = copy.deepcopy(self.schema)
                candidate['metadata']['services'][0]['min_table_bytes'] = bytes_
                with self.assertRaisesRegex(ValueError, 'size word'):
                    GEN.validate(candidate)
        candidate = copy.deepcopy(self.schema)
        candidate['metadata']['services'][0]['semantic_revision'] = -1
        with self.assertRaises(ValueError):
            GEN.validate(candidate)
        fixture = GEN.load(ROOT / 'abi/fixtures/metadata/schema.json')
        candidate = copy.deepcopy(self.schema)
        candidate['metadata']['profiles'] = fixture['metadata']['profiles']
        build = dict(target='test-only-le64', used=[dict(kind='host', name='heap.alloc')],
                     floor=0, services=['core.usage'], features=[])
        decoded = decode(candidate, encode(candidate, build))
        self.assertEqual(decoded['services'], [dict(key='core.usage', major=1,
                                                    semantic_revision=0, min_table_bytes=0)])

    def test_first_metadata_catalogs_obey_released_pre_metadata_floor(self):
        prior = copy.deepcopy(self.schema)
        del prior['metadata']
        prior['minor'] = 1
        trusted = GEN.lock_record(prior, released_minor=1)
        examples = {
            'features': dict(key='test.feature', revision=1, since=1),
            'services': dict(key='test.service', major=1, semantic_revision=1,
                             min_table_bytes=8, since=1),
        }
        for kind, item in examples.items():
            with self.subTest(kind=kind):
                candidate = copy.deepcopy(self.schema)
                candidate['minor'] = 2
                # Only this requirement is new after the released minor 1.
                candidate['metadata']['services'] = []
                candidate['metadata']['features'] = []
                candidate['metadata'][kind] = [copy.deepcopy(item)]
                with self.assertRaisesRegex(ValueError, 'backdated metadata requirement'):
                    GEN.check_lock(trusted, candidate)
                candidate['metadata'][kind][0]['since'] = 2
                GEN.check_lock(trusted, candidate)
                # Encoding must carry the new requirement even when the only
                # host entry selected dates from the released minor 1.
                fixture = GEN.load(ROOT / 'abi/fixtures/metadata/schema.json')
                candidate['metadata']['profiles'] = fixture['metadata']['profiles']
                GEN.check_lock(trusted, candidate)
                build = dict(target='test-only-le64', used=[dict(kind='host', name='heap.alloc')],
                             floor=0, services=[], features=[])
                build[kind] = [item['key']]
                self.assertEqual(decode(candidate, encode(candidate, build))['needs_minor'], 2)


if __name__ == '__main__':
    unittest.main()
