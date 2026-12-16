"""Check that adapting a dump cannot substitute a real storage engine."""

import tempfile
import unittest
from pathlib import Path

from prepare_mydumper_views import prepare


class PrepareViewsTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.src = Path(tmp.name) / "source"
        self.dst = Path(tmp.name) / "copy"
        self.src.mkdir()
        (self.src / "metadata").write_bytes(b"[`d`.`v`]\nis_view = 1\nschema_checksum = F22\n")
        (self.src / "d.v-schema-view.sql").write_bytes(b"CREATE VIEW v AS SELECT 'ENGINE=MEMORY';")
        self.placeholder = self.src / "d.v-schema.sql"
        self.sql = (b"/*!40101 SET NAMES binary*/;\nCREATE TABLE IF NOT EXISTS `v`(\n"
                    b"`a` int,\n`b` int\n) ENGINE=MEMORY;\n")
        self.placeholder.write_bytes(self.sql)
        (self.src / "d.real-schema.sql").write_bytes(self.sql.replace(b"`v`", b"`real`"))

    def test_copy_only_declared_placeholder(self):
        self.assertEqual(prepare(self.src, self.dst), [self.placeholder.name])
        self.assertEqual(self.placeholder.read_bytes(), self.sql)
        for f in self.src.iterdir():
            expected = self.sql.replace(b"MEMORY", b"InnoDB") if f == self.placeholder else f.read_bytes()
            self.assertEqual((self.dst / f.name).read_bytes(), expected)

    def test_never_overwrite(self):
        self.dst.mkdir()
        with self.assertRaises(FileExistsError):
            prepare(self.src, self.dst)
        self.assertTrue(self.dst.is_dir())
        with self.assertRaises(ValueError):
            prepare(self.src, self.src / "nested")

    def test_reject_mismatched_or_unknown_layout(self):
        for sql in [self.sql + b"DROP TABLE real;", self.sql.replace(b"`v`", b"`real`"),
                    self.sql.replace(b"int", b"text")]:
            self.placeholder.write_bytes(sql)
            with self.assertRaises(ValueError):
                prepare(self.src, self.dst)
            self.assertFalse(self.dst.exists())

    def test_reject_incomplete_or_unmarked_view(self):
        (self.src / "metadata").write_bytes(b"[`d`.`v`]\nrows=0\n")
        with self.assertRaises(ValueError):
            prepare(self.src, self.dst)


if __name__ == "__main__":
    unittest.main()
