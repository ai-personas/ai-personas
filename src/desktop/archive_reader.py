"""Read TAR/ZIP metadata or stream one regular member within a bounded byte limit."""
import io
import json
import os
import stat
import sys
import tarfile
import zipfile

MAX_MEMBER_BYTES = 64 * 1024 * 1024
MAX_ARCHIVE_ENTRIES = 100_000
CHUNK_SIZE = 65536
RATIO_GUARD_THRESHOLD_BYTES = 1024 * 1024
MAX_COMPRESSION_RATIO = 200
_ZIP_MAGIC_PREFIXES = (b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08")


def _limit_error(limit: int) -> str:
    if limit >= 1024 * 1024 and limit % (1024 * 1024) == 0:
        return f"Archive member exceeds the {limit // (1024 * 1024)} MiB preview extraction limit."
    return f"Archive member exceeds the {limit} byte preview extraction limit."


def _remove_quietly(path: str) -> None:
    try:
        os.unlink(path)
    except OSError:
        pass


def _starts_with_zip_magic(source: str) -> bool:
    try:
        with open(source, "rb") as f:
            magic = f.read(4)
    except OSError:
        return False
    return magic in _ZIP_MAGIC_PREFIXES and zipfile.is_zipfile(source)


def _stream_bounded(
    member,
    output,
    limit: int = MAX_MEMBER_BYTES,
    *,
    truncate: bool = False,
    compressed_size: int = 0,
    member_name: str = "",
) -> tuple[int, bool]:
    """Stream at most `limit` bytes to `output`, reading at most `limit + 1` bytes."""
    if limit < 0:
        raise ValueError("Preview byte limit must be non-negative.")

    if limit <= CHUNK_SIZE:
        probe = member.read(limit + 1)
        probe_len = len(probe)
        if compressed_size > 0 and probe_len > RATIO_GUARD_THRESHOLD_BYTES:
            if probe_len > compressed_size * MAX_COMPRESSION_RATIO:
                raise ValueError(
                    f"ZIP member `{member_name}` exceeds the safe compression ratio limit "
                    f"({probe_len} bytes from {compressed_size} compressed bytes)."
                )
        if probe_len > limit:
            if not truncate:
                raise ValueError(_limit_error(limit))
            if limit > 0:
                output.write(probe[:limit])
            return limit, True
        if probe:
            output.write(probe)
        return probe_len, False

    extracted = 0
    written = 0
    max_probe = limit + 1
    while extracted < max_probe:
        to_read = min(CHUNK_SIZE, max_probe - extracted)
        chunk = member.read(to_read)
        if not chunk:
            break
        extracted += len(chunk)
        if compressed_size > 0 and extracted > RATIO_GUARD_THRESHOLD_BYTES:
            if extracted > compressed_size * MAX_COMPRESSION_RATIO:
                raise ValueError(
                    f"ZIP member `{member_name}` exceeds the safe compression ratio limit "
                    f"({extracted} bytes from {compressed_size} compressed bytes)."
                )
        if extracted > limit:
            if not truncate:
                raise ValueError(_limit_error(limit))
            remaining = limit - written
            if remaining > 0:
                output.write(chunk[:remaining])
                written += remaining
            return written, True
        output.write(chunk)
        written += len(chunk)
    return written, False


def _inspect_tar(
    archive: tarfile.TarFile,
    destination: str | None,
    wanted: int | None,
    expected_name: str | None,
    limit: int,
    truncate: bool,
    sink=None,
) -> list[dict] | tuple[int, bool]:
    if wanted is not None and wanted < 0:
        raise ValueError("The selected member is no longer present in this package.")

    entries = []
    index = 0
    while (entry := archive.next()) is not None:
        if wanted is not None:
            if index != wanted:
                archive.members.clear()
                index += 1
                continue
            if entry.name != expected_name:
                raise ValueError(
                    "The package changed since it was opened. Return to the file list and select it again."
                )
            if not entry.isfile() or entry.issym() or entry.islnk():
                raise ValueError(
                    "Only regular archive members have a file preview; links are not followed."
                )
            if entry.size < 0:
                raise ValueError("Archive member has an invalid negative size.")
            if not truncate and entry.size > limit:
                raise ValueError(_limit_error(limit))
            extracted_handle = archive.extractfile(entry)
            if extracted_handle is None:
                raise ValueError(
                    "Only regular archive members have a file preview; links are not followed."
                )
            try:
                with extracted_handle as member:
                    if sink is not None:
                        result = _stream_bounded(member, sink, limit, truncate=truncate)
                    else:
                        assert destination is not None
                        with open(destination, "wb") as output:
                            result = _stream_bounded(member, output, limit, truncate=truncate)
            except Exception:
                if destination is not None:
                    _remove_quietly(destination)
                raise
            archive.members.clear()
            return result

        if not entry.isdir():
            if len(entries) >= MAX_ARCHIVE_ENTRIES:
                raise ValueError("Archive exceeds the maximum preview entry limit.")
            note = None
            if entry.issym():
                note = f"Symbolic link to {entry.linkname} (not followed)"
            elif entry.islnk():
                note = f"Hard link to {entry.linkname} (not followed)"
            elif not entry.isfile():
                note = "Special archive entry; no file preview"
            entries.append(
                dict(index=index, name=entry.name, size=max(entry.size, 0), note=note)
            )
        archive.members.clear()
        index += 1

    if wanted is not None:
        raise ValueError("The selected member is no longer present in this package.")
    assert destination is not None
    with open(destination, "w", encoding="utf-8") as output:
        json.dump(entries, output, ensure_ascii=True)
    return entries


def _zip_entry_note(info: zipfile.ZipInfo) -> tuple[bool, str | None]:
    unix_mode = (info.external_attr >> 16) & 0xFFFF
    file_type = stat.S_IFMT(unix_mode)
    if file_type == stat.S_IFLNK:
        return False, "Symbolic link (not followed)"
    if info.is_dir() or file_type not in (0, stat.S_IFREG):
        return False, "Special archive entry; no file preview"
    if info.flag_bits & 0x1:
        return False, "Encrypted entry"
    return True, None


def _inspect_zip(
    zf: zipfile.ZipFile,
    destination: str | None,
    wanted: int | None,
    expected_name: str | None,
    limit: int,
    truncate: bool,
    sink=None,
) -> list[dict] | tuple[int, bool]:
    infolist = zf.infolist()
    if wanted is not None:
        if wanted < 0 or wanted >= len(infolist):
            raise ValueError("The selected member is no longer present in this package.")
        info = infolist[wanted]
        if info.filename != expected_name:
            raise ValueError(
                "The package changed since it was opened. Return to the file list and select it again."
            )
        regular, note = _zip_entry_note(info)
        if not regular:
            if note == "Encrypted entry":
                raise ValueError("Encrypted archive members cannot be previewed.")
            raise ValueError(
                "Only regular archive members have a file preview; links are not followed."
            )
        size = info.file_size
        if size < 0:
            raise ValueError("Archive member has an invalid negative size.")
        if not truncate and size > limit:
            raise ValueError(_limit_error(limit))
        compressed_size = info.compress_size
        if (
            compressed_size > 0
            and size > RATIO_GUARD_THRESHOLD_BYTES
            and size > compressed_size * MAX_COMPRESSION_RATIO
        ):
            raise ValueError(
                f"ZIP member `{info.filename}` exceeds the safe compression ratio limit "
                f"({size} bytes from {compressed_size} compressed bytes)."
            )
        try:
            with zf.open(info, "r") as member:
                if sink is not None:
                    written, truncated = _stream_bounded(
                        member,
                        sink,
                        limit,
                        truncate=truncate,
                        compressed_size=compressed_size,
                        member_name=info.filename,
                    )
                else:
                    assert destination is not None
                    with open(destination, "wb") as output:
                        written, truncated = _stream_bounded(
                            member,
                            output,
                            limit,
                            truncate=truncate,
                            compressed_size=compressed_size,
                            member_name=info.filename,
                        )
                if not truncate and written != size:
                    raise ValueError("The ZIP member size differs from its directory entry.")
        except Exception:
            if destination is not None:
                _remove_quietly(destination)
            raise
        return written, truncated

    entries = []
    for index, info in enumerate(infolist):
        if info.is_dir():
            continue
        if len(entries) >= MAX_ARCHIVE_ENTRIES:
            raise ValueError("Archive exceeds the maximum preview entry limit.")
        _, note = _zip_entry_note(info)
        entries.append(
            dict(index=index, name=info.filename, size=max(info.file_size, 0), note=note)
        )
    assert destination is not None
    with open(destination, "w", encoding="utf-8") as output:
        json.dump(entries, output, ensure_ascii=True)
    return entries


def read_member_preview(
    source: str,
    wanted: int,
    expected_name: str,
    limit: int = MAX_MEMBER_BYTES,
) -> tuple[bytes, bool]:
    """Read at most `limit` preview bytes of one member (probing `limit + 1`) without loading full data."""
    buffer = io.BytesIO()
    if _starts_with_zip_magic(source):
        with zipfile.ZipFile(source, mode="r") as zf:
            _, truncated = _inspect_zip(
                zf, None, wanted, expected_name, limit, True, sink=buffer
            )
            return buffer.getvalue(), truncated
    try:
        with tarfile.open(source, mode="r:*") as archive:
            _, truncated = _inspect_tar(
                archive, None, wanted, expected_name, limit, True, sink=buffer
            )
            return buffer.getvalue(), truncated
    except tarfile.ReadError:
        if not zipfile.is_zipfile(source):
            raise
    with zipfile.ZipFile(source, mode="r") as zf:
        _, truncated = _inspect_zip(
            zf, None, wanted, expected_name, limit, True, sink=buffer
        )
        return buffer.getvalue(), truncated


def inspect_archive(
    source: str,
    destination: str,
    wanted: int | None = None,
    expected_name: str | None = None,
    limit: int = MAX_MEMBER_BYTES,
    *,
    truncate: bool = False,
) -> None:
    if _starts_with_zip_magic(source):
        with zipfile.ZipFile(source, mode="r") as zf:
            _inspect_zip(zf, destination, wanted, expected_name, limit, truncate)
        return
    try:
        archive = tarfile.open(source, mode="r:*")
    except tarfile.ReadError:
        if not zipfile.is_zipfile(source):
            raise
        with zipfile.ZipFile(source, mode="r") as zf:
            _inspect_zip(zf, destination, wanted, expected_name, limit, truncate)
        return
    with archive:
        _inspect_tar(archive, destination, wanted, expected_name, limit, truncate)


def main() -> None:
    raw_args = sys.argv[1:]
    truncate = False
    preview_limit = None
    positional = []
    for arg in raw_args:
        if not positional and arg.startswith("--preview-bytes="):
            preview_limit = int(arg.split("=", 1)[1])
            truncate = True
        else:
            positional.append(arg)

    if len(positional) not in (2, 4, 5):
        raise ValueError(
            "Usage: archive_reader.py [--preview-bytes=N] <source> <destination> [<index> <name> [<limit>]]"
        )

    source, destination = positional[0], positional[1]
    wanted = int(positional[2]) if len(positional) >= 4 else None
    expected_name = positional[3] if len(positional) >= 4 else None
    limit = (
        preview_limit
        if preview_limit is not None
        else (int(positional[4]) if len(positional) == 5 else MAX_MEMBER_BYTES)
    )
    inspect_archive(
        source,
        destination,
        wanted=wanted,
        expected_name=expected_name,
        limit=limit,
        truncate=truncate,
    )


if __name__ == "__main__":
    main()
