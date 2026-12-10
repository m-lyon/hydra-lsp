"""Decorators bound under other names, for the decorator-alias tests."""

import builtins as b
import functools as ft
import typing as t
from builtins import classmethod as cm
from builtins import staticmethod as sm
from types import SimpleNamespace
from typing import overload as ov
from typing_extensions import type_check_only as tco

static = staticmethod
other = SimpleNamespace(overload=lambda function: function)


class AliasedFactory:
    @b.staticmethod
    def module_static(value): ...

    @b.classmethod
    def module_class(cls, value): ...

    @sm
    def imported_static(value): ...

    @cm
    def imported_class(cls, value): ...

    @static
    def assigned_static(value): ...

    @ft.staticmethod
    def other_module_static(self, value): ...


@ov
def load(path: str) -> str: ...
@ov
def load(path: str, *, binary: bool) -> bytes: ...
def load(path, *, binary=False): ...


@t.overload
def save(path: str) -> None: ...
@t.overload
def save(path: str, data: bytes) -> None: ...
def save(path, data=None): ...


@other.overload
def not_overloaded(path: str) -> None: ...


@tco
def stub_only() -> None: ...
