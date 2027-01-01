"""Check source fixture integrity and expected-row distinctions without a vendor database."""
import sqlite3
import unittest
from oracle import expected, queries, setup, verify


class Oracle(unittest.TestCase):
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

    def test_reject_omitted_and_wrong_vendor_rows(self):
        pg = expected("postgresql")
        verify("postgresql", pg)
        with self.assertRaises(ValueError):
            verify("postgresql", pg.replace("on-INNER\t1\t10\n", "", 1))
        with self.assertRaises(ValueError):
            verify("postgresql", expected("mariadb"))


if __name__ == "__main__":
    unittest.main()
