"""Read the single bare executable from a workspace release archive."""

import stat
import sys
import tarfile
import zipfile
from pathlib import Path


def read_binary(path, name):
    def check_member(members, actual_name):
        if len(members) != 1 or actual_name != name:
            raise ValueError(f"archive must contain exactly one member named {name!r}")

    if path.name.endswith('.zip'):
        with zipfile.ZipFile(path) as archive:
            members = archive.infolist()
            check_member(members, members[0].orig_filename if members else None)
            member = members[0]
            kind = stat.S_IFMT(member.external_attr >> 16)
            if member.is_dir() or member.external_attr & 0x10 or kind not in (0, stat.S_IFREG):
                raise ValueError("archive member must be a regular file")
            data = archive.read(member)
            size = member.file_size
    else:
        with tarfile.open(path, 'r:gz') as archive:
            members = archive.getmembers()
            check_member(members, members[0].name if members else None)
            member = members[0]
            if member.type not in (tarfile.REGTYPE, tarfile.AREGTYPE):
                raise ValueError("archive member must be a regular file")
            if not member.mode & 0o111:
                raise ValueError("archive member is not executable")
            with archive.extractfile(member) as source:
                data = source.read()
            size = member.size
            # tarfile stops at the end marker; finish reading the gzip stream
            # so a missing or corrupt gzip footer cannot pass.
            while archive.fileobj.read(65536):
                pass
    if not data or len(data) != size:
        raise ValueError("empty or truncated archive member")
    return data


if __name__ == '__main__':
    archive_path, member_name, output = sys.argv[1:]
    Path(output).write_bytes(read_binary(Path(archive_path), member_name))
