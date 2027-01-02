"""Check source fixture integrity and expected-row distinctions without a vendor database."""
from pathlib import Path
import sqlite3
import unittest
from oracle import expected, queries, setup, verify


class Oracle(unittest.TestCase):
    def test_fixture_schema_admits_all_columns_in_kleio_profile(self):
        # The leased SQL profile currently admits only ASCII alphanumeric
        # identifiers starting with a letter. Keep the equivalent fixtures
        # within that subset; this test is not a general SQL grammar verifier.
        ddl = [line for line in setup("postgresql").splitlines()
               if line.startswith("CREATE TABLE ")]
        self.assertEqual(len(ddl), 2)
        rust = (Path(__file__).resolve().parents[2] / "json_join_witness.rs").read_text()
        for line in ddl:
            name, columns = line.removeprefix("CREATE TABLE ").removesuffix(");").split(" (", 1)
            for identifier in [name, *(column.strip().split()[0] for column in columns.split(","))]:
                self.assertRegex(identifier, r"^[A-Za-z][A-Za-z0-9]*$")
            self.assertIn(f'"{line.removesuffix(";")}"', rust)

    def test_independent_raw_text_engine(self):
        # SQLite TEXT gives independent equality, NULL and join algebra for the
        # MariaDB raw-text subset only. It says nothing about MariaDB JSON_EQUALS.
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.executescript(setup("mariadb").replace(" k JSON,", " k TEXT,"))
        lines = []
        for query in queries("mariadb").splitlines():
            if query.startswith("SELECT ") and "'structural-" not in query:
                for row in db.execute(query):
                    lines.append("\t".join(map(str, row)))
        want = [line for line in expected("mariadb").splitlines()
                if not line.startswith("structural-")]
        self.assertEqual(lines, want)

    def test_expected_semantics_differ(self):
        pg = expected("postgresql")
        maria = expected("mariadb")
        self.assertIn("on-INNER\t1\t10\n", pg)
        self.assertNotIn("on-INNER\t1\t10\n", maria)
        self.assertIn("structural-INNER\t1\t10\n", maria)
        self.assertIn("on-INNER\t5\t50\n", pg)
        self.assertNotIn("on-INNER\t5\t50\n", maria)
        self.assertNotIn("-FULL", maria)
        for actual in (pg, maria):
            self.assertNotIn("\t3\t30\n", actual)
            self.assertIn("on-INNER\t4\t40\n", actual)

    def test_mariadb_structural_guard_and_historical_null_failure(self):
        maria = queries("mariadb")
        guarded = [line for line in maria.splitlines() if "'structural-" in line]
        self.assertEqual(len(guarded), 3)
        for line in guarded:
            self.assertIn("l.k IS NOT NULL AND r.k IS NOT NULL AND JSON_EQUALS(l.k, r.k)", line)
        # Preserve the exact 11.4.14 INNER null-match failure as a negative
        # control rather than teaching Kleio or the expected table bad parity.
        qualified = expected("mariadb")
        regressed = qualified.replace("structural-INNER\t1\t11\n",
                                     "structural-INNER\t1\t11\nstructural-INNER\t1\t30\n", 1)
        with self.assertRaises(ValueError):
            verify("mariadb", regressed)
        self.assertEqual(len(qualified.splitlines()), 68)

    def test_reject_omitted_and_wrong_vendor_rows(self):
        pg = expected("postgresql")
        verify("postgresql", pg)
        with self.assertRaises(ValueError):
            verify("postgresql", pg.replace("on-INNER\t1\t10\n", "", 1))
        with self.assertRaises(ValueError):
            verify("postgresql", expected("mariadb"))


if __name__ == "__main__":
    unittest.main()
