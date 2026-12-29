"""Every name declared in ``_loop.pyi`` must exist on the compiled module.

A stub entry with no runtime counterpart passes type checking and then fails
with ``AttributeError`` (issue #127).
"""

from __future__ import annotations

import ast
import pathlib

import rsloop._loop as native

STUB = pathlib.Path(native.__file__).with_name("_loop.pyi")
if not STUB.exists():
    STUB = pathlib.Path(__file__).parents[1] / "python" / "rsloop" / "_loop.pyi"


def _declared() -> list[tuple[str, str | None, str]]:
    """(label, owner class or None, name) for each stub function and class member."""
    names: list[tuple[str, str | None, str]] = []
    for node in ast.parse(STUB.read_text()).body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            names.append((node.name, None, node.name))
        elif isinstance(node, ast.ClassDef):
            names.append((node.name, None, node.name))
            for member in node.body:
                if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    names.append((f"{node.name}.{member.name}", node.name, member.name))
                elif isinstance(member, ast.AnnAssign) and isinstance(
                    member.target, ast.Name
                ):
                    names.append(
                        (f"{node.name}.{member.target.id}", node.name, member.target.id)
                    )
    return names


def test_stub_declarations_exist_at_runtime() -> None:
    missing = []
    for label, owner, name in _declared():
        target = native if owner is None else getattr(native, owner)
        if not hasattr(target, name):
            missing.append(label)
    assert not missing, f"_loop.pyi declares names missing at runtime: {missing}"


def test_slow_callback_duration_is_a_property_not_a_method() -> None:
    import rsloop

    loop = rsloop.new_event_loop()
    try:
        loop.slow_callback_duration = 0.5
        assert loop.slow_callback_duration == 0.5
        assert not hasattr(loop, "set_slow_callback_duration")
    finally:
        loop.close()
