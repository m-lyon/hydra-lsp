"""A module-level function that shadows the builtin `staticmethod`."""


def staticmethod(function):
    return function


class Shadowed:
    @staticmethod
    def method(self, value): ...
