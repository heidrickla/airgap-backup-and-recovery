# Writes one filesystem as a POSIX tar archive the way GNU tar does, for a server that has no
# GNU tar: a small Red Hat, Alma or Rocky system has Python (its package manager needs it) but
# no tar. Uses only the standard library, back to Python 3.6. Speaks to people in tar's words,
# since the backup server already knows those.
# usage: python3 source_tar.py <folder> [<path to leave out, ./ in front> ...]
import errno
import os
import resource
import stat
import struct
import sys

BLOCK = 512
PIECE = 1 << 20
ACL = {b"system.posix_acl_access": b"SCHILY.acl.access", b"system.posix_acl_default": b"SCHILY.acl.default"}
TAGS = {1: "user:", 2: "user:%d", 4: "group:", 8: "group:%d", 16: "mask:", 32: "other:"}


class Archive:
    def __init__(self, leave_out):
        self.out = os.fdopen(1, "wb", PIECE)
        self.written = 0
        self.code = 0
        self.links = {}
        self.leave_out = leave_out

    def write(self, data):
        self.out.write(data)
        self.written += len(data)

    def pad(self, size):
        self.write(bytes(-size % BLOCK))

    def say(self, code, name, text):
        shown = "".join(chr(b) if 32 <= b < 127 and b != 92 else "\\%03o" % b for b in name)
        sys.stderr.write("tar: %s: %s\n" % (shown, text))
        self.code = max(self.code, code)

    def trouble(self, name, what, error):
        if error.errno in (errno.ENOENT, errno.ESTALE):
            self.say(1, name, "File removed before we read it")
        else:
            self.say(2, name, "Cannot %s: %s" % (what, os.strerror(error.errno)))

    def header(self, name, info, kind, size=0, link=b"", extra=()):
        records = list(extra)

        def octal(value, width, key):
            if 0 <= value < 8 ** (width - 1):
                return b"%0*o\0" % (width - 1, value)
            records.append((key, b"%d" % value))
            return b"0" * (width - 1) + b"\0"

        def text(value, width, key):
            if len(value) > width or any(b > 126 for b in value):
                records.append((key, value))
                value = bytes(b if b < 127 else 95 for b in value[:width])
            return value.ljust(width, b"\0")

        whole, part = divmod(info.st_mtime_ns, 10 ** 9)
        if part or whole < 0:
            sign = b"-" if info.st_mtime_ns < 0 else b""
            records.append((b"mtime", b"%s%d.%09d" % ((sign,) + divmod(abs(info.st_mtime_ns), 10 ** 9))))
        device = kind in b"34"
        block = b"".join((
            text(name, 100, b"path"),
            b"%07o\0" % stat.S_IMODE(info.st_mode),
            octal(info.st_uid, 8, b"uid"),
            octal(info.st_gid, 8, b"gid"),
            octal(size, 12, b"size"),
            b"%011o\0" % min(max(whole, 0), 8 ** 11 - 1),
            b" " * 8,
            kind,
            text(link, 100, b"linkpath"),
            b"ustar\00000",
            bytes(64),
            b"%07o\0" % (os.major(info.st_rdev) if device else 0),
            b"%07o\0" % (os.minor(info.st_rdev) if device else 0),
        )).ljust(BLOCK, b"\0")
        if records:
            body = b"".join(self.record(key, value) for key, value in records)
            self.write(self.summed(b"".join((
                b"./PaxHeaders/x".ljust(100, b"\0"), b"0000644\0", b"0000000\0", b"0000000\0",
                b"%011o\0" % len(body), b"%011o\0" % 0, b" " * 8, b"x", bytes(100), b"ustar\00000",
            )).ljust(BLOCK, b"\0")))
            self.write(body)
            self.pad(len(body))
        self.write(self.summed(block))

    @staticmethod
    def summed(block):
        return block[:148] + b"%06o\0 " % sum(block) + block[156:]

    @staticmethod
    def record(key, value):
        rest = len(key) + len(value) + 3
        length = rest + len(str(rest))
        length = rest + len(str(length))
        return b"%d %s=%s\n" % (length, key, value)

    def attributes(self, name, path):
        found = []
        try:
            names = os.listxattr(path, follow_symlinks=False)
        except OSError as error:
            if error.errno not in (errno.ENOTSUP, errno.ENOSYS):
                self.trouble(name, "llistxattr", error)
            return found
        for key in names:
            key = os.fsencode(key)
            try:
                value = os.getxattr(path, key, follow_symlinks=False)
            except OSError as error:
                if error.errno != errno.ENODATA:
                    self.trouble(name, "lgetxattr", error)
                continue
            if key in ACL:
                entries = []
                for tag, rights, who in struct.iter_unpack("<HHI", value[4:]):
                    entry = TAGS[tag] % who if "%" in TAGS[tag] else TAGS[tag]
                    bits = "".join(c if rights & b else "-" for c, b in (("r", 4), ("w", 2), ("x", 1)))
                    entries.append("%s:%s" % (entry, bits))
                found.append((ACL[key], "\n".join(entries).encode() + b"\n"))
            else:
                found.append((b"SCHILY.xattr." + key, value))
        return found

    def add(self, parent, base, name, device):
        """Stores one thing and, for a folder, all that is in it."""
        if name in self.leave_out:
            return
        path = b"/proc/self/fd/%d/%s" % (parent, base)
        try:
            info = os.stat(base, dir_fd=parent, follow_symlinks=False)
        except OSError as error:
            return self.trouble(name, "stat", error)
        mode = info.st_mode
        if stat.S_ISSOCK(mode):
            return self.say(0, name, "socket ignored")
        if stat.S_ISDIR(mode):
            return self.folder(parent, base, name, path, device)
        first = self.links.get((info.st_dev, info.st_ino)) if info.st_nlink > 1 else None
        if first is not None:
            return self.header(name, info, b"1", link=first)
        if stat.S_ISREG(mode):
            stored = self.file(parent, base, name, path)
        elif stat.S_ISLNK(mode):
            try:
                target = os.readlink(base, dir_fd=parent)
            except OSError as error:
                return self.trouble(name, "readlink", error)
            self.header(name, info, b"2", link=target, extra=self.attributes(name, path))
            stored = True
        else:
            kind = b"3" if stat.S_ISCHR(mode) else b"4" if stat.S_ISBLK(mode) else b"6"
            self.header(name, info, kind, extra=self.attributes(name, path))
            stored = True
        if stored and info.st_nlink > 1:
            self.links[(info.st_dev, info.st_ino)] = name

    def folder(self, parent, base, name, path, device):
        try:
            here = os.open(base, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
        except OSError as error:
            return self.trouble(name, "open", error)
        try:
            info = os.fstat(here)
            self.header(name + b"/", info, b"5", extra=self.attributes(name, path))
            if info.st_dev != device:
                return
            try:
                names = os.listdir(here)
            except OSError as error:
                return self.trouble(name, "open", error)
            for child in sorted(os.fsencode(n) for n in names):
                self.add(here, child, name + b"/" + child, device)
        finally:
            os.close(here)

    def file(self, parent, base, name, path):
        try:
            # A pipe put in the file's place must not make this wait for a writer.
            source = os.open(base, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
        except OSError as error:
            self.trouble(name, "open", error)
            return False
        try:
            info = os.fstat(source)
            if not stat.S_ISREG(info.st_mode):
                self.say(1, name, "File removed before we read it")
                return False
            size = info.st_size
            extra = self.attributes(name, path)
            parts = self.parts(source, info)
            if parts is None:
                self.header(name, info, b"0", size, extra=extra)
                stored = size
                parts = [(0, size)]
            else:
                shape = b"%d\n" % len(parts) + b"".join(b"%d\n%d\n" % part for part in parts)
                shape += bytes(-len(shape) % BLOCK)
                stored = len(shape) + sum(length for _, length in parts)
                extra += [(b"GNU.sparse.major", b"1"), (b"GNU.sparse.minor", b"0"),
                          (b"GNU.sparse.name", name), (b"GNU.sparse.realsize", b"%d" % size)]
                self.header(b"./GNUSparseFile/x", info, b"0", stored, extra=extra)
                self.write(shape)
            short = 0
            for offset, length in parts:
                end = offset + length
                while offset < end:
                    try:
                        data = os.pread(source, min(PIECE, end - offset), offset)
                    except OSError as error:
                        self.say(2, name, "Read error at byte %d: %s" % (offset, os.strerror(error.errno)))
                        data = bytes(min(PIECE, end - offset))
                    if not data:
                        short += end - offset
                        while offset < end:
                            data = bytes(min(PIECE, end - offset))
                            self.write(data)
                            offset += len(data)
                        break
                    self.write(data)
                    offset += len(data)
            self.pad(stored)
            after = os.fstat(source)
            if short:
                self.say(1, name, "File shrank by %d bytes; padding with zeros" % short)
            elif (after.st_ctime_ns, after.st_size) != (info.st_ctime_ns, size):
                self.say(1, name, "file changed as we read it")
            return True
        finally:
            os.close(source)

    @staticmethod
    def parts(source, info):
        """Where a file with holes has data, or None for one that is stored whole."""
        if info.st_blocks * 512 >= info.st_size:
            return None
        parts, at = [], 0
        while at < info.st_size:
            try:
                start = os.lseek(source, at, os.SEEK_DATA)
                end = min(os.lseek(source, start, os.SEEK_HOLE), info.st_size)
            except OSError as error:
                if error.errno == errno.ENXIO:
                    break
                return None
            if start >= info.st_size or end <= start:
                break
            parts.append((start, end - start))
            at = end
        if not parts or sum(parts[-1]) < info.st_size:
            parts.append((info.st_size, 0))
        return parts

    def close(self):
        self.write(bytes(2 * BLOCK))
        self.write(bytes(-self.written % (20 * BLOCK)))
        self.out.flush()


def main():
    limit = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    resource.setrlimit(resource.RLIMIT_NOFILE, (limit, limit))
    sys.setrecursionlimit(20000)
    top = os.open(sys.argv[1], os.O_RDONLY | os.O_DIRECTORY)
    archive = Archive({os.fsencode(p) for p in sys.argv[2:]})
    archive.folder(top, b".", b".", b"/proc/self/fd/%d/." % top, os.fstat(top).st_dev)
    archive.close()
    return archive.code


if __name__ == "__main__":
    try:
        CODE = main()
    except BrokenPipeError:
        CODE = 141
    # The connection may be gone, and Python would complain about that on its way out.
    sys.stderr.flush()
    os._exit(CODE)
