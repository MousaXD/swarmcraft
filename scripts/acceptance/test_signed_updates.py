"""Keep synthetic update acceptance distinct from actual published assets."""
from contextlib import redirect_stderr
import io
from pathlib import Path
import unittest

import signed_updates


class SignedUpdateAcceptanceArguments(unittest.TestCase):
    def parse(self, *args):
        return signed_updates.parse_args(["--bin", "candidate/bin", "--artifacts", "evidence", *args])

    def reject(self, *args):
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
            self.parse(*args)
        self.assertEqual(error.exception.code, 2)

    def test_published_mode_retains_required_real_save(self):
        args = self.parse("--published", "published-assets", "--save", "disposable-save")
        self.assertFalse(args.fixture_only)
        self.assertEqual(args.published, Path("published-assets").resolve())
        self.assertEqual(args.save, Path("disposable-save").resolve())

    def test_fixture_mode_has_no_external_save_or_published_input(self):
        args = self.parse("--fixture-only")
        self.assertTrue(args.fixture_only)
        self.assertIsNone(args.published)
        self.assertIsNone(args.save)

    def test_no_implicit_fixture_fallback(self):
        self.reject()
        self.reject("--save", "disposable-save")
        self.reject("--published", "published-assets")

    def test_mixed_provenance_modes_refused(self):
        self.reject("--fixture-only", "--published", "published-assets")
        self.reject("--fixture-only", "--save", "disposable-save")


if __name__ == "__main__":
    unittest.main()
