import io
import stat
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

from release_archive import read_binary


class ReleaseArchiveTests(unittest.TestCase):
    def test_tar_contract(self):
        with tempfile.TemporaryDirectory() as tmp:
            for binary in ('kanade', 'kanade-agent', 'kanade-backend', 'kanade-client'):
                path = Path(tmp) / f'{binary}-x86_64-unknown-linux-musl.tar.gz'
                def member(name=binary, kind=tarfile.REGTYPE, mode=0o755, data=b'payload'):
                    info = tarfile.TarInfo(name)
                    info.type, info.mode, info.size = kind, mode, len(data)
                    return info, io.BytesIO(data)

                def write(entries):
                    with tarfile.open(path, 'w:gz') as archive:
                        for info, data in entries:
                            archive.addfile(info, data)

                write([member()])
                self.assertEqual(read_binary(path, binary), b'payload')
                compressed = path.read_bytes()
                path.write_bytes(compressed[:-4])
                with self.assertRaises((EOFError, OSError, tarfile.ReadError)):
                    read_binary(path, binary)
                for entries in ([], [member(binary + '-x86_64-unknown-linux-musl')],
                                [member('./' + binary)], [member('../' + binary)],
                                [member('/' + binary)], [member('dir/' + binary)],
                                [member(kind=tarfile.SYMTYPE)], [member(kind=tarfile.LNKTYPE)],
                                [member(kind=tarfile.DIRTYPE)], [member(mode=0o644)],
                                [member(data=b'')], [member(), member()],
                                [member(), member('extra', tarfile.SYMTYPE)]):
                    with self.subTest(binary=binary, entries=entries):
                        write(entries)
                        with self.assertRaises(ValueError):
                            read_binary(path, binary)
                path.write_bytes(b'not an archive')
                with self.assertRaises(tarfile.ReadError):
                    read_binary(path, binary)

    def test_zip_contract(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'kanade-agent-x86_64-pc-windows-msvc.zip'
            name = 'kanade-agent.exe'
            def write(entries):
                with zipfile.ZipFile(path, 'w') as archive:
                    for filename, mode, data in entries:
                        info = zipfile.ZipInfo(filename)
                        info.external_attr = mode << 16
                        archive.writestr(info, data)

            valid = (name, stat.S_IFREG | 0o644, b'payload')
            write([valid])
            self.assertEqual(read_binary(path, name), b'payload')
            for entries in ([], [('kanade-agent-x86_64-pc-windows-msvc.exe', 0, b'x')],
                            [('../' + name, 0, b'x')], [('dir/' + name, 0, b'x')],
                            [(name, stat.S_IFLNK, b'x')], [(name, stat.S_IFDIR, b'x')],
                            [(name, 0, b'')], [valid, ('extra', 0, b'x')]):
                with self.subTest(entries=entries):
                    write(entries)
                    with self.assertRaises(ValueError):
                        read_binary(path, name)
            with self.assertWarns(UserWarning):
                write([valid, valid])
            with self.assertRaises(ValueError):
                read_binary(path, name)
            path.write_bytes(b'not an archive')
            with self.assertRaises(zipfile.BadZipFile):
                read_binary(path, name)


if __name__ == '__main__':
    unittest.main()
