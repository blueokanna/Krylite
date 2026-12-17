"""Standard-library binding for the Krylite native engine's C ABI."""

from __future__ import annotations

import ctypes
from contextlib import contextmanager
from dataclasses import dataclass
from functools import cache
from os import PathLike, fspath
from pathlib import Path
from threading import Lock, Thread, current_thread
from typing import Generator, Iterable
from weakref import finalize

__all__ = ["Connection", "KryliteError", "Result", "connect"]

_Path = str | PathLike[str]
_Value = None | int | float | str | bytes
_Parameter = _Value | bytearray | memoryview
_Handle = ctypes.c_uint64
_ABI_VERSION = 1
_NULL, _INTEGER, _REAL, _TEXT, _BLOB = range(5)
_LIBRARY_LOCK = Lock()
_ERROR_NAMES = (
    "success", "invalid argument", "invalid handle", "transaction state",
    "storage", "indeterminate", "poisoned", "corrupt", "conflict", "busy",
    "buffer too small", "out of memory", "limit", "invalid config", "invalid schema",
    "invalid value", "already exists", "no table", "no column", "constraint",
    "bindings", "unsupported", "syntax", "internal",
)


class KryliteError(Exception):
    """A native failure with its operation, packed status, code, and detail."""

    def __init__(self, operation: str, status: int) -> None:
        self.operation = operation
        self.status = status
        self.code = status & 0xFFFFFFFF
        self.detail = status >> 32
        name = _ERROR_NAMES[self.code] if self.code < len(_ERROR_NAMES) else "unknown error"
        super().__init__(f"{operation} failed with {name} (code {self.code}, detail {self.detail})")


@dataclass(frozen=True)
class Result:
    """An owned snapshot with columns and rows, or a count of changed rows."""

    columns: tuple[str, ...] = ()
    rows: tuple[tuple[_Value, ...], ...] = ()
    changes: int | None = None


class _NativeValue(ctypes.Structure):
    _fields_ = [
        ("kind", ctypes.c_uint32),
        ("reserved", ctypes.c_uint32),
        ("integer", ctypes.c_int64),
        ("real", ctypes.c_double),
        ("data", ctypes.c_void_p),
        ("length", ctypes.c_size_t),
    ]


class _NativeBytes(ctypes.Structure):
    _fields_ = [("data", ctypes.c_void_p), ("length", ctypes.c_size_t)]


class _ResultInfo(ctypes.Structure):
    _fields_ = [
        ("kind", ctypes.c_uint32),
        ("reserved", ctypes.c_uint32),
        ("changes", ctypes.c_uint64),
        ("rows", ctypes.c_size_t),
        ("columns", ctypes.c_size_t),
    ]


@cache
def _load_library(path: str) -> ctypes.CDLL:
    library = ctypes.CDLL(path)
    try:
        version = library.krylite_abi_version
        version.argtypes = []
        version.restype = ctypes.c_uint32
        actual_version = version()
        if actual_version != _ABI_VERSION:
            raise OSError(f"Krylite ABI version {actual_version} is incompatible with {_ABI_VERSION}")

        size = ctypes.c_size_t
        handle_out = ctypes.POINTER(_Handle)
        signatures = {
            "krylite_open": [ctypes.c_char_p, size, handle_out],
            "krylite_open_memory": [handle_out],
            "krylite_close": [_Handle],
            "krylite_begin": [_Handle],
            "krylite_commit": [_Handle, handle_out],
            "krylite_rollback": [_Handle],
            "krylite_checkpoint": [_Handle],
            "krylite_prepare": [ctypes.c_char_p, size, handle_out],
            "krylite_parameter_count": [_Handle, ctypes.POINTER(size)],
            "krylite_execute": [_Handle, _Handle, ctypes.POINTER(_NativeValue), size, handle_out],
            "krylite_statement_release": [_Handle],
            "krylite_result_get_info": [_Handle, ctypes.POINTER(_ResultInfo)],
            "krylite_result_column": [_Handle, size, ctypes.POINTER(_NativeBytes)],
            "krylite_result_row": [_Handle, size, ctypes.POINTER(_NativeValue), size],
            "krylite_result_release": [_Handle],
        }
        for name, arguments in signatures.items():
            function = getattr(library, name)
            function.argtypes = arguments
            function.restype = ctypes.c_uint64
    except AttributeError as error:
        raise OSError(f"Krylite library is missing a required ABI export: {error}") from error
    return library


def _call(function, *arguments) -> None:
    status = function(*arguments)
    if status & 0xFFFFFFFF:
        raise KryliteError(function.__name__, status)


def _cleanup_on_error(error: BaseException, cleanup, *arguments) -> None:
    try:
        cleanup(*arguments)
    except BaseException as cleanup_error:
        raise error from cleanup_error


@contextmanager
def _owned_handle(acquire, release, *arguments) -> Generator[int, None, None]:
    handle = _Handle()
    try:
        _call(acquire, *arguments, ctypes.byref(handle))
        if not handle.value:
            raise RuntimeError(f"{acquire.__name__} returned a null handle")
        yield handle.value
    except BaseException as error:
        if handle.value:
            _cleanup_on_error(error, _call, release, handle.value)
        raise
    else:
        _call(release, handle.value)


def _pack_parameters(parameters: Iterable[_Parameter]):
    if isinstance(parameters, (str, bytes, bytearray, memoryview)):
        raise TypeError("parameters must be an iterable of SQL values")
    values = tuple(parameters)
    packed = (_NativeValue * len(values))()
    for index, value in enumerate(values):
        item = packed[index]
        if value is None:
            item.kind = _NULL
        elif isinstance(value, int):
            if not -(1 << 63) <= value < (1 << 63):
                raise OverflowError(f"parameter {index + 1} exceeds the signed 64-bit integer range")
            item.kind = _INTEGER
            item.integer = value
        elif isinstance(value, float):
            item.kind = _REAL
            item.real = value
        elif isinstance(value, (str, bytes, bytearray, memoryview)):
            item.kind = _TEXT if isinstance(value, str) else _BLOB
            payload = value.encode("utf-8") if isinstance(value, str) else bytes(value)
            if payload:
                # The ctypes array retains the cast pointer and its bytes for the native call.
                item.data = ctypes.cast(ctypes.c_char_p(payload), ctypes.c_void_p)
                item.length = len(payload)
        else:
            raise TypeError(f"unsupported SQL parameter {index + 1} of type {type(value).__name__}")
    return packed


def _copy_bytes(value: _NativeBytes | _NativeValue) -> bytes:
    if not value.length:
        return b""
    if not value.data:
        raise RuntimeError("Krylite returned nonempty bytes with a null pointer")
    return ctypes.string_at(value.data, value.length)


def _copy_value(value: _NativeValue) -> _Value:
    if value.kind == _NULL:
        return None
    if value.kind == _INTEGER:
        return value.integer
    if value.kind == _REAL:
        return value.real
    if value.kind == _TEXT:
        return _copy_bytes(value).decode("utf-8")
    if value.kind == _BLOB:
        return _copy_bytes(value)
    raise RuntimeError(f"Krylite returned unknown value kind {value.kind}")


def _copy_result(library: ctypes.CDLL, handle: int) -> Result:
    info = _ResultInfo()
    _call(library.krylite_result_get_info, handle, ctypes.byref(info))
    if info.kind == 0:
        return Result(changes=info.changes)
    if info.kind != 1:
        raise RuntimeError(f"Krylite returned unknown result kind {info.kind}")

    columns = []
    name = _NativeBytes()
    for column in range(info.columns):
        _call(library.krylite_result_column, handle, column, ctypes.byref(name))
        columns.append(_copy_bytes(name).decode("utf-8"))
    rows = []
    values = (_NativeValue * info.columns)()
    for row in range(info.rows):
        _call(library.krylite_result_row, handle, row, values, info.columns)
        rows.append(tuple(_copy_value(value) for value in values))
    return Result(tuple(columns), tuple(rows))


class Connection:
    """A managed database connection created by :func:`connect`."""

    def __init__(self, library: ctypes.CDLL, path: _Path | None) -> None:
        self._library = library
        self._lock = Lock()
        self._transaction_owner: Thread | None = None
        self._handle = _Handle()
        try:
            if path is None:
                _call(library.krylite_open_memory, ctypes.byref(self._handle))
            else:
                encoded = fspath(path).encode("utf-8")
                _call(library.krylite_open, encoded, len(encoded), ctypes.byref(self._handle))
            if not self._handle.value:
                raise RuntimeError("Krylite returned a null connection handle")
            self._finalizer = finalize(self, library.krylite_close, self._handle.value)
        except BaseException as error:
            if self._handle.value:
                _cleanup_on_error(error, _call, library.krylite_close, self._handle.value)
            raise

    def _active_handle(self) -> int:
        if not self._handle.value:
            raise RuntimeError("Krylite connection is closed")
        owner = self._transaction_owner
        if owner is not None and owner is not current_thread():
            raise RuntimeError("Krylite transaction belongs to another thread")
        return self._handle.value

    def __enter__(self) -> Connection:
        with self._lock:
            self._active_handle()
        return self

    def __exit__(self, _exc_type, exc, _traceback) -> None:
        if exc is None:
            self.close()
        else:
            _cleanup_on_error(exc, self.close)

    def __reduce__(self):
        raise TypeError("Krylite connections cannot be copied or pickled")

    def close(self) -> None:
        """Close the connection. Repeated calls are safe."""
        with self._lock:
            if self._transaction_owner is not None:
                raise RuntimeError("Cannot close a Krylite connection during a transaction")
            if self._handle.value:
                _call(self._library.krylite_close, self._handle.value)
                self._handle.value = 0
                self._finalizer.detach()

    def execute(self, sql: str, parameters: Iterable[_Parameter] = ()) -> Result:
        """Prepare and execute one SQL statement with positional parameters."""
        if not isinstance(sql, str):
            raise TypeError("SQL must be a string")
        encoded = sql.encode("utf-8")
        values = _pack_parameters(parameters)
        library = self._library
        with self._lock:
            handle = self._active_handle()
            with _owned_handle(library.krylite_prepare, library.krylite_statement_release,
                               encoded, len(encoded)) as statement:
                with _owned_handle(library.krylite_execute, library.krylite_result_release,
                                   handle, statement, values if len(values) else None,
                                   len(values)) as result:
                    return _copy_result(library, result)

    @contextmanager
    def transaction(self) -> Generator[Connection, None, None]:
        """Commit on normal exit and roll back on an exception.

        While the transaction is active, its connection is exclusive to the
        entering thread. Nested transactions raise RuntimeError.
        """
        library = self._library
        sequence = _Handle()
        owner = current_thread()
        with self._lock:
            handle = self._active_handle()
            if self._transaction_owner is not None:
                raise RuntimeError("Krylite transactions cannot be nested")
            _call(library.krylite_begin, handle)
            self._transaction_owner = owner
        try:
            yield self
        except BaseException as error:
            with self._lock:
                try:
                    _cleanup_on_error(error, _call, library.krylite_rollback, handle)
                finally:
                    self._transaction_owner = None
            raise
        else:
            with self._lock:
                try:
                    _call(library.krylite_commit, handle, ctypes.byref(sequence))
                finally:
                    self._transaction_owner = None

    def checkpoint(self) -> None:
        """Checkpoint the database."""
        with self._lock:
            _call(self._library.krylite_checkpoint, self._active_handle())


def connect(library_path: _Path, path: _Path | None = None) -> Connection:
    """Open a database using the given native library file.

    Omit path for an in-memory database, or supply the durable database directory.
    Use the returned connection as a context manager or call its close method.
    """
    filename = str(Path(library_path).resolve(strict=True))
    with _LIBRARY_LOCK:
        library = _load_library(filename)
    return Connection(library, path)
