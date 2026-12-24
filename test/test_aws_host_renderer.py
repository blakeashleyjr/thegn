"""Regression fixtures for the AWS user-data renderer's input contract."""

import subprocess
import unittest
from pathlib import Path


RENDERER = Path(__file__).resolve().parents[1] / "packaging/aws-host/render-user-data.sh"
BASE = [
    str(RENDERER),
    "--region", "us-east-1",
    "--volume-id", "vol-0123456789abcdef0",
    "--kms-key", "alias/thegn-seal",
]


class AwsHostRendererTests(unittest.TestCase):
    def render(self, *extra):
        return subprocess.run(
            [*BASE, "--image", "registry.example.test/thegn:v1.2.3", *extra],
            check=False,
            capture_output=True,
            text=True,
        )

    def test_rejects_mutable_or_malformed_image_references(self):
        for image in (
            "registry.example.test/thegn:vlatest",
            "registry.example.test/thegn@sha256:",
            "registry.example.test/thegn:latest",
        ):
            with self.subTest(image=image):
                result = subprocess.run(
                    [*BASE, "--image", image], capture_output=True, text=True
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_rejects_free_form_serve_arguments(self):
        result = self.render("--serve-args", "--advertise-host example.test")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")

    def test_generated_provisioning_does_not_write_as_root_through_service_paths(self):
        result = self.render()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("runuser -u 1000", result.stdout)
        self.assertIn("set -o noclobber", result.stdout)
        self.assertNotIn("chown 1000:1000 /data/seal.key.kms", result.stdout)
        self.assertIn("existing [secrets].key_source conflicts", result.stdout)
        self.assertIn("mounted_uuid", result.stdout)


if __name__ == "__main__":
    unittest.main()
