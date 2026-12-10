import json
from pathlib import Path
import tempfile
import unittest
import package_cli as p

class LicenseTests(unittest.TestCase):
    def test_missing_license_is_not_silently_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            crate={"name":"unlisted","version":"1.0.0","license":"MIT","license_file":None,"manifest_path":str(root/"Cargo.toml")}
            with self.assertRaises(ValueError): p.license_files(crate,root)
    def test_ordinary_licenses_and_nested_notices_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);(root/"LICENSE-MIT").write_text("fixture MIT")
            (root/"LICENSES").mkdir();(root/"LICENSES"/"extra.txt").write_text("fixture notice")
            (root/"secret.txt").write_text("must not be packaged")
            crate={"name":"fixture","version":"1.0.0","license":"MIT","license_file":None,"manifest_path":str(root/"Cargo.toml")}
            names=[n for n,_ in p.license_files(crate,root)]
            self.assertEqual(names,["LICENSE-MIT","LICENSES/extra.txt"])
    def test_path_outside_crate_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);crate_dir=root/"crate";crate_dir.mkdir();(root/"NOTICE").write_text("outside")
            crate={"name":"fixture","version":"1.0.0","license":"MIT","license_file":"../NOTICE","manifest_path":str(crate_dir/"Cargo.toml")}
            with self.assertRaises(ValueError):p.license_files(crate,root)
    def test_exact_elf_architecture(self):
        data=bytearray(64);data[:6]=b"\x7fELF\x02\x01";data[18:20]=(62).to_bytes(2,"little")
        self.assertTrue(p.is_linux_x64(bytes(data)))
        data[18:20]=(3).to_bytes(2,"little")
        self.assertFalse(p.is_linux_x64(bytes(data)))
    def test_archive_exact_entries_and_sha(self):
        with tempfile.TemporaryDirectory() as tmp:
            target=Path(tmp)/"qa.tar.gz";items={"backup-system-x86_64-linux":(b"fixture binary",0o755),"licenses/fixture/NOTICE":(b"notice",0o644)}
            evidence=p.write_verified_archive(target,items)
            self.assertEqual(set(evidence),set(items));self.assertEqual(evidence["backup-system-x86_64-linux"]["bytes"],14)
            self.assertEqual(evidence["licenses/fixture/NOTICE"]["sha256"],p.hash_bytes(b"notice"))
if __name__=="__main__":unittest.main()