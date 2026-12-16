"""Prints what Windows UI Automation sees of Baleya's window: every element,
its type, name and place. The app test runs it when a step fails.

    python tests/app/dump.py
"""
import sys
import time

from pywinauto import Desktop


def window():
    deadline = time.time() + 120
    while time.time() < deadline:
        for w in Desktop(backend="uia").windows():
            if w.window_text() == "Baleya":
                return w
        time.sleep(2)
    sys.exit("no window called Baleya appeared")


def dump(element, depth=0):
    info = element.element_info
    rect = info.rectangle
    print(
        f"{'  ' * depth}{info.control_type} name={info.name!r} "
        f"id={info.automation_id!r} at=({rect.left},{rect.top},{rect.width()}x{rect.height()})"
    )
    for child in element.children():
        dump(child, depth + 1)


w = window()
print("== the window, as Windows sees it")
dump(w)
