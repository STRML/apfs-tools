"""Unit tests for tm-file-versions.py: /usr/bin/python3 -m unittest scripts/test_tm_file_versions.py"""
import importlib.util
import io
import os
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout

_spec = importlib.util.spec_from_file_location(
    "tfv", os.path.join(os.path.dirname(os.path.abspath(__file__)), "tm-file-versions.py"))
tfv = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(tfv)


def setxattr(path, value):
    subprocess.run(["xattr", "-w", tfv.UUID_XATTR, value, path], check=True)


class Lineage(unittest.TestCase):
    def test_empty_inheritance_is_just_the_newest(self):
        self.assertEqual(tfv.lineage_from("C", {}), {"C"})

    def test_chain_of_three_resolves(self):
        self.assertEqual(tfv.lineage_from("C", {"A": "B", "B": "C", "X": "Y"}), {"A", "B", "C"})

    def test_non_string_inheritance_is_setup_error(self):
        with self.assertRaises(tfv.Setup):
            tfv.lineage_from("C", {"A": 1})


class Folders(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp()
        for name in ("A", "B", "stray"):
            os.mkdir(os.path.join(self.d, name))
        setxattr(os.path.join(self.d, "A"), "U1")

    def tearDown(self):
        shutil.rmtree(self.d)

    def test_folder_without_uuid_is_skipped(self):
        self.assertEqual(os.path.basename(tfv.lineage_folder(self.d, {"U1"})), "A")

    def test_two_lineage_folders_refused(self):
        setxattr(os.path.join(self.d, "B"), "U1")
        with self.assertRaises(tfv.Unreadable):
            tfv.lineage_folder(self.d, {"U1"})

    def test_other_volume_is_ignored(self):
        setxattr(os.path.join(self.d, "B"), "U9")
        self.assertEqual(os.path.basename(tfv.lineage_folder(self.d, {"U1"})), "A")

    def test_no_lineage_folder_refused(self):
        with self.assertRaises(tfv.Unreadable):
            tfv.lineage_folder(self.d, {"U7"})


class Walk(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp()
        os.makedirs(os.path.join(self.d, "vol", "dir"))
        with open(os.path.join(self.d, "vol", "dir", "f"), "w") as f:
            f.write("x")
        os.symlink("/etc", os.path.join(self.d, "vol", "link"))
        os.mkdir(os.path.join(self.d, "vol", "locked"))
        os.chmod(os.path.join(self.d, "vol", "locked"), 0)

    def tearDown(self):
        os.chmod(os.path.join(self.d, "vol", "locked"), 0o755)
        shutil.rmtree(self.d)

    def walk(self, target):
        return tfv.lstat_walk(os.path.join(self.d, "vol"), tfv.target_parts(target))

    def test_regular_file_found(self):
        self.assertEqual(self.walk("dir/f").st_size, 1)

    def test_missing_file_is_absent(self):
        self.assertIsNone(self.walk("dir/nope"))

    def test_file_used_as_dir_is_absent(self):
        self.assertIsNone(self.walk("dir/f/x"))

    def test_symlink_component_refused(self):
        with self.assertRaises(tfv.Unreadable):
            self.walk("link/hosts")

    def test_permission_denied_is_unreadable(self):
        with self.assertRaises(tfv.Unreadable):
            self.walk("locked/x")

    def test_directory_target_refused(self):
        with self.assertRaises(tfv.Unreadable):
            self.walk("dir")


class TargetParts(unittest.TestCase):
    def test_leading_slash_is_dropped(self):
        self.assertEqual(tfv.target_parts("/Users/sam/f"), ["Users", "sam", "f"])

    def test_bad_targets_refused(self):
        for bad in ("", "/", ".", "dir/../f", "f/.", "f/", "a//b"):
            with self.subTest(bad=bad), self.assertRaises(tfv.Setup):
                tfv.target_parts(bad)


class Summary(unittest.TestCase):
    def run_summary(self, records):
        with redirect_stdout(io.StringIO()) as out:
            bad = tfv.summarize(records)
        return out.getvalue(), bad

    def test_shared_inode_counts_once_with_max_allocation(self):
        out, bad = self.run_summary([(1, 10.0, 2 ** 30, 2 ** 30), (1, 10.0, 2 ** 30, 4096), (2, 11.0, 2 ** 30, 2 ** 30)])
        self.assertIn("stored copies (inodes): 2", out)
        self.assertIn("allocated total: 2.0 GiB", out)
        self.assertIn("copies held by a single snapshot: 1", out)
        self.assertEqual(bad, set())

    def test_inode_with_two_mtimes_is_inconsistent(self):
        _, bad = self.run_summary([(1, 10, 5, 4096), (1, 12, 5, 4096)])
        self.assertEqual(bad, {1})

    def test_one_nanosecond_mtime_difference_is_caught(self):
        t = 1795981942 * 10 ** 9
        _, bad = self.run_summary([(1, t, 5, 4096), (1, t + 1, 5, 4096)])
        self.assertEqual(bad, {1})


class Decoding(unittest.TestCase):
    def test_invalid_bytes_in_diagnostics_do_not_raise(self):
        self.assertEqual(tfv.text(b"bad \xff byte\n"), "bad � byte")


class MountState(unittest.TestCase):
    def test_plain_directory_is_not_mounted(self):
        d = tempfile.mkdtemp()
        self.assertIs(tfv.mount_state(d), False)
        os.rmdir(d)

    def test_lookup_error_is_unknown_not_unmounted(self):
        self.assertIsNone(tfv.mount_state("/nonexistent-tm-file-versions-test"))

    def test_unknown_state_ends_as_stuck_mount(self):
        m = tfv.Mounter("disk-unused")
        os.rmdir(m.point)
        m.point = "/nonexistent-tm-file-versions-test"
        tfv.UNMOUNT_TRIES, saved = 1, tfv.UNMOUNT_TRIES
        try:
            with self.assertRaises(tfv.StuckMount):
                m.unmount()
        finally:
            tfv.UNMOUNT_TRIES = saved


class MounterState(unittest.TestCase):
    def test_unmount_is_a_no_op_when_nothing_is_mounted(self):
        m = tfv.Mounter("disk-unused")
        m.unmount()
        m.close()
        self.assertFalse(os.path.exists(m.point))


if __name__ == "__main__":
    unittest.main()
