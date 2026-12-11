"""Decorators imported from a module that re-exports them."""

from .compat import overload, sm


class Factory:
    @sm
    def make(value): ...


@overload
def load(path: str) -> str: ...
@overload
def load(path: str, *, binary: bool) -> bytes: ...
def load(path, *, binary=False): ...
