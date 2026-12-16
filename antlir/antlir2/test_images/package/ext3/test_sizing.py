# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.


import importlib.resources
import struct
import unittest


LARGE_FILE_SIZE = 256 * 1024 * 1024


class TestSizing(unittest.TestCase):
    def test_default_is_minimally_sized(self) -> None:
        with importlib.resources.path(__package__, "default.ext3") as path:
            self.assertAlmostEqual(
                path.stat().st_size,
                LARGE_FILE_SIZE,
                # why is this so off? no idea
                delta=50 * 1024 * 1024,
            )

    def test_free_mb(self) -> None:
        with importlib.resources.path(__package__, "free_mb.ext3") as path:
            with path.open("rb") as image:
                image.seek(1024)
                superblock = image.read(64)
            self.assertEqual(struct.unpack_from("<H", superblock, 56)[0], 0xEF53)
            free_blocks = struct.unpack_from("<I", superblock, 12)[0]
            log_block_size = struct.unpack_from("<I", superblock, 24)[0]
            self.assertLessEqual(log_block_size, 6)
            block_size = 1024 << log_block_size
            self.assertGreaterEqual(free_blocks * block_size, 256 * 1024 * 1024)

    def test_size_mb(self) -> None:
        with importlib.resources.path(__package__, "size_mb.ext3") as path:
            self.assertEqual(path.stat().st_size, 1024 * 1024 * 1024)

    def test_empty(self) -> None:
        with importlib.resources.path(__package__, "empty.ext3") as path:
            self.assertLess(path.stat().st_size, 2 * 1024 * 1024)
