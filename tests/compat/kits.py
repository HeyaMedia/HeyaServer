"""Read the data models in Jellyfin's app kits, and check an answer as strictly as an app does.

Kotlin reads jellyfin-sdk-kotlin (Android TV, Android, Findroid) and Swift reads
jellyfin-sdk-swift (Swiftfin). Dart reads the models of Finamp. All only read the sources and run nothing.
"""

import datetime
import pathlib
import re
import uuid


def read(path):
    return path.read_text(encoding="utf-8", errors="replace")


def route(path):
    return re.sub(r"\{\w+\}|\\\([^)]*\)", "{}", path).lower()


class Kotlin:
    """One missing field without a default ends the reading of the whole answer."""

    def __init__(self, root):
        root = pathlib.Path(root)
        self.models, self.enums, self.answers = {}, {}, {}
        for path in root.glob("jellyfin-model/src/commonMain/kotlin-generated/**/*.kt"):
            text = re.sub(r"/\*.*?\*/", "", read(path), flags=re.S)
            if found := re.search(r"enum class (\w+)", text):
                self.enums[found[1]] = set(re.findall(r'@SerialName\("([^"]*)"\)', text))
            elif found := re.search(r"data class (\w+)\((.*?)\n\)", text, re.S):
                fields = re.findall(r'@SerialName\("([^"]+)"\)\s*(?:@\w+(?:\([^)]*\))?\s*)*'
                                    r"public val \w+: ([^=\n]+?)( = [^\n]+)?,?\n", found[2] + "\n")
                self.models[found[1]] = [(name, kind.strip(), bool(usual)) for name, kind, usual in fields]
        for path in root.glob("jellyfin-api/src/commonMain/kotlin-generated/**/*Api.kt"):
            for method, kind, address in re.findall(
                    r'api\.`?(get|post|delete)`?<(.*?)>\(\s*"([^"]+)"', read(path)):
                self.answers[method.upper(), route(address)] = kind

    def problems(self, kind, value, at="$"):
        kind = kind.strip()
        optional, kind = kind.endswith("?"), kind.rstrip("?")
        if value is None:
            return [] if optional else [(at, "null")]
        if found := re.fullmatch(r"(?:List|Collection|Set)<(.*)>", kind):
            if not isinstance(value, list):
                return [(at, "no list")]
            return [p for one in value for p in self.problems(found[1], one, at + "[]")]
        if found := re.fullmatch(r"Map<(\w+), (.*)>", kind):
            if not isinstance(value, dict):
                return [(at, "no map")]
            keys = self.enums.get(found[1])
            return [(at, f"unknown key {key!r}") for key in value if keys and key not in keys] + [
                p for one in value.values() for p in self.problems(found[2], one, at + ".{}")]
        if kind in self.models:
            if not isinstance(value, dict):
                return [(at, "no object")]
            result = []
            for name, inner, usual in self.models[kind]:
                if name in value:
                    result += self.problems(inner, value[name], f"{at}.{name}")
                elif not usual and not inner.endswith("?"):
                    result.append((f"{at}.{name}", "missing"))
            return result
        if kind in self.enums:
            return [] if value in self.enums[kind] else [(at, f"unknown value {value!r}")]
        return [] if self.simple(kind, value) else [(at, f"no {kind}: {value!r}")]

    @staticmethod
    def simple(kind, value):
        if kind in ("UUID", "DateTime"):
            try:
                uuid.UUID(value) if kind == "UUID" else datetime.datetime.fromisoformat(value)
                return True
            except (AttributeError, TypeError, ValueError):
                return False
        if kind in ("String", "Boolean"):
            return isinstance(value, str if kind == "String" else bool)
        if kind in ("Int", "Long"):
            most = 2 ** (31 if kind == "Int" else 63)
            return isinstance(value, int) and not isinstance(value, bool) and -most <= value < most
        return kind in ("Float", "Double") and isinstance(value, (int, float)) and not isinstance(value, bool)


class Swift(Kotlin):
    """Few fields are required, but each one that is there must have its type."""

    def __init__(self, root):
        root = pathlib.Path(root) / "Sources"
        self.models, self.enums, self.answers = {}, {}, {}
        for path in root.glob("Entities/*.swift"):
            text = read(path)
            if found := re.search(r"enum (\w+): String", text):
                self.enums[found[1]] = {value or name for name, value in
                                        re.findall(r'case `?(\w+)`?(?: = "([^"]*)")?', text)}
            elif found := re.search(r"struct (\w+): ", text):
                self.models[found[1]] = [
                    (name, self.turn(kind) + "?" * bool(optional), bool(optional)) for optional, kind, name in
                    re.findall(r'decode(IfPresent)?\((.+?)\.self, forKey: "([^"]+)"\)', text)]
        for path in root.glob("Paths/*.swift"):
            for kind, address, method in re.findall(
                    r'(?:->|:) Request<([^\n]+)> \{\s*Request\(\s*(?:path|url): "([^"]+)",\s*method: "(\w+)"',
                    read(path)):
                self.answers[method, route(address)] = self.turn(kind)

    @classmethod
    def turn(cls, kind):
        optional, kind = "?" * kind.endswith("?"), kind.rstrip("?")
        if found := re.fullmatch(r"\[(\w+): (.*)\]", kind):
            kind = f"Map<{found[1]}, {cls.turn(found[2])}>"
        elif found := re.fullmatch(r"\[(.*)\]", kind):
            kind = f"List<{cls.turn(found[1])}>"
        return {"Bool": "Boolean", "Date": "DateTime", "Int": "Long"}.get(kind, kind) + optional


class Dart(Kotlin):
    """Finamp reads with code that a tool wrote. A cast without a question mark must hold."""

    KINDS = {"bool": "Boolean", "String": "String", "num": "Double", "List<dynamic>": "List", "Map": "Map"}

    def __init__(self, root):
        self.models, self.enums, self.answers = {}, {}, {}
        text = read(pathlib.Path(root) / "lib/models/jellyfin_models.g.dart")
        for model, body in re.findall(r"^(\w+) _\$\w+FromJson\(\s*Map(?:<[^>]*>)? json,?\s*\) =>(.*?);\n", text, re.S | re.M):
            # One part for each field, up to the next that begins with a name and a colon.
            fields = {}
            for part in re.split(r"\n\s*(?:\w+:\s|\.\.\w+ =\s)", body):
                found = re.search(r"json\['(\w+)'\]( as ([\w<>]+)(\??))?", part)
                if not found:
                    continue
                name, cast, kind, optional = found.groups()
                optional = bool(optional) or f"json['{name}'] == null" in part or not cast
                inner = re.search(r"(\w+)\.fromJson", part)
                if "as List" in part:
                    kind = f"List<{inner[1] if inner else 'Any'}>"
                elif inner:
                    kind = inner[1]
                else:
                    kind = "Long" if ".toInt()" in part else self.KINDS.get(kind, "Any")
                fields[name] = (name, kind + "?" * optional, optional)
            self.models[model] = list(fields.values())

    def simple(self, kind, value):
        return kind in ("Any", "Map") or kind not in ("Long", "Double", "String", "Boolean") or super().simple(kind, value)
