import importlib.util, json, pathlib, tempfile, unittest, sys
ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))

spec = importlib.util.spec_from_file_location('manifest', ROOT / 'scripts/update-manifest.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

notes_spec = importlib.util.spec_from_file_location('release_notes', ROOT / 'scripts/release-notes.py')
release_notes = importlib.util.module_from_spec(notes_spec)
notes_spec.loader.exec_module(release_notes)

class UpdateManifestTests(unittest.TestCase):
    def test_current_package_version_has_valid_release_notes(self):
        version = json.loads((ROOT / 'package.json').read_text(encoding='utf-8'))['version']
        notes_path = ROOT / f'docs/releases/v{version}.md'
        self.assertTrue(notes_path.is_file(), f'Missing release notes file: {notes_path}')
        raw = notes_path.read_text(encoding='utf-8')
        heading = f'# OmaScribe {version}'
        self.assertTrue(raw.startswith(heading + '\n'), f'{notes_path} must start with {heading!r}')
        body_tail = raw.removeprefix(heading).lstrip()
        self.assertTrue(body_tail, f'{notes_path} must contain release note body text')
        rendered = release_notes.body(version)
        self.assertTrue(rendered.startswith(heading + '\n'))
        self.assertEqual(rendered.count(heading), 1)
        self.assertIn(body_tail.splitlines()[0], rendered)
        for suffix in (
            'macOS-AppleSilicon.dmg',
            'macOS-Intel.dmg',
            'Windows-x64.exe',
            'Linux-x64.AppImage',
            'Linux-x64.deb',
        ):
            self.assertIn(f'/releases/download/v{version}/OmaScribe_{version}_{suffix}', rendered)
        with tempfile.TemporaryDirectory() as root:
            assets = pathlib.Path(root)
            for suffix in module.TARGETS.values():
                name = f'OmaScribe_{version}_{suffix}'
                (assets / name).write_bytes(b'payload')
                (assets / (name + '.sig')).write_text('signature', encoding='utf-8')
                (assets / (name + '.verified.json')).write_text(
                    json.dumps({'file': name, 'version': version, 'verified': True}),
                    encoding='utf-8',
                )
            built = module.manifest(assets, version, raw)
            self.assertEqual(built['version'], version)
            self.assertEqual(built['notes'], raw)
            self.assertEqual(set(built['platforms']), set(module.TARGETS))

    def test_partial_or_wrong_version_native_build_cannot_publish_updates(self):
        with tempfile.TemporaryDirectory() as root:
            assets = pathlib.Path(root)
            with self.assertRaises(AssertionError):
                module.manifest(assets, '0.3.1', 'Notes')
            for suffix in module.TARGETS.values():
                name = f'OmaScribe_0.3.1_{suffix}'
                (assets/name).write_bytes(b'payload')
                (assets/(name+'.sig')).write_text('signature')
                (assets/(name+'.verified.json')).write_text(json.dumps({'file':name,'version':'0.3.1','verified':True}))
            self.assertEqual(set(module.manifest(assets, '0.3.1', 'Notes')['platforms']), set(module.TARGETS))
            (assets/(name+'.verified.json')).write_text(json.dumps({'file':name,'version':'0.3.0','verified':True}))
            with self.assertRaises(AssertionError):
                module.manifest(assets, '0.3.1', 'Notes')

    def test_runtime_updates_use_separate_signed_assets(self):
        with tempfile.TemporaryDirectory() as root:
            assets=pathlib.Path(root)
            for suffix in module.TARGETS.values():
                name=f'OmaScribe_0.3.3_{suffix}'.replace('.app.tar.gz','-runtime.app.tar.gz').replace('.exe','-runtime.exe').replace('.AppImage','-runtime.AppImage')
                (assets/name).write_bytes(b'runtime only')
                (assets/(name+'.sig')).write_text('signature')
                (assets/(name+'.verified.json')).write_text(json.dumps({'file':name,'version':'0.3.3','verified':True}))
            result=module.manifest(assets,'0.3.3','Notes',runtime=True)
            self.assertEqual(len(result['platforms']),4)
            for data in result['platforms'].values():
                self.assertIn('/v0.3.3-updates/',data['url'])
                self.assertIn('-runtime.',data['url'])
            with self.assertRaises(AssertionError):module.manifest(assets,'0.3.3','Notes')


class RuntimeInventoryTests(unittest.TestCase):
    def test_payload_inventory_rejects_models_but_allows_runtime_libraries(self):
        spec = importlib.util.spec_from_file_location("runtime_update", pathlib.Path(__file__).parents[1] / "scripts/native-runtime-update.py")
        runtime = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(runtime)
        listing = """Path = update.exe
Type = Nsis
----------
Path = $INSTDIR\\native\\runtime\\omascribe-cli.exe
Path = $INSTDIR\\native\\runtime\\omascribe-asr.exe
Path = $INSTDIR\\native\\runtime\\llama\\llama-server.exe
Path = $INSTDIR\\native\\runtime\\llama\\build-info.json
"""
        runtime.assert_runtime_inventory(listing + "Path = native\\runtime\\sherpa-onnx-c-api.dll\n")
        for member in ["native\\models\\tokens.txt", "native\\weights.gguf", "native\\encoder.onnx"]:
            with self.assertRaises(AssertionError): runtime.assert_runtime_inventory(listing + "Path = " + member)
