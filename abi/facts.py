#!/usr/bin/env python3
"""Lists the constants and struct layouts of the guest ABI in abi/napi.txt.

They come from the public headers, as clang compiles them for wasm32. The
`import` and `export` lines of the file come from the functions the host
registers: see `facts` in src/guest/imports.rs. The Wasmer repository checks the
file against its record of the stable ABI, and documents the format in
docs/workflows/abi-changes.md.
"""

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FACTS = ROOT / "abi/napi.txt"
SOURCE = """
#include "node_api.h"
#include "unofficial_napi.h"
#include "napi_temporal.h"
"""
CLANG = [
    os.environ.get("CLANG", "clang"),
    "--target=wasm32",
    "-ffreestanding",
    "-Wno-deprecated-declarations",
    "-DNAPI_EXPERIMENTAL",
    f"-I{ROOT / 'include'}",
    "-xc",
    "-",
]

# The guest passes the size or version of these, so a later version can append
# fields. Every other struct is final.
GROWS = {
    "unofficial_napi_bytecode_open_options",
    "unofficial_napi_code_generation_policy",
    "unofficial_napi_env_create_options",
    "unofficial_napi_env_hooks",
    "unofficial_napi_heap_statistics",
    "unofficial_napi_module_create_options",
    # By the version of the create options.
    "unofficial_napi_module_create_result",
    "unofficial_napi_module_hooks",
    "unofficial_napi_realm_options",
    "unofficial_napi_runtime_options",
}
SIZED_BY_OTHER = {"unofficial_napi_module_create_result"}

# Native addons only: no host reads it from a guest.
NATIVE_STRUCTS = {"napi_module"}

MACROS = {
    "NAPI_AUTO_LENGTH",
    "UNOFFICIAL_NAPI_BYTECODE_OPEN_OPTIONS_V1_SIZE",
    "UNOFFICIAL_NAPI_HEAP_SPACE_NAME_MAX_LENGTH",
    "UNOFFICIAL_NAPI_MODULE_CREATE_OPTIONS_V1_SIZE",
    "unofficial_napi_non_constructible",
}
# Combines the values defined so far, so it changes.
MOVING = {"unofficial_napi_heap_stat_all"}
# What a header offers its includer, not values that cross the ABI.
OTHER_MACROS = {
    "NAPI_EXPERIMENTAL",
    "NAPI_EXTENSION_WASMER_EXTERN",
    "NAPI_EXTERN",
    "NAPI_MODULE_EXPORT",
    "NAPI_MODULE_INITIALIZER",
    "NAPI_MODULE_INITIALIZER_BASE",
    "NAPI_NO_RETURN",
    "NAPI_VERSION_EXPERIMENTAL",
    "NODE_API_MODULE_GET_API_VERSION",
    "NODE_API_MODULE_GET_API_VERSION_BASE",
    "UNOFFICIAL_NAPI_SUPPRESS_DEPRECATED_BEGIN",
    "UNOFFICIAL_NAPI_SUPPRESS_DEPRECATED_END",
}

SCALARS = {
    "_Bool": "u8",
    "bool": "u8",
    "char": "u8",
    "unsigned char": "u8",
    "unsigned short": "u16",
    "int": "s32",
    "long": "s32",
    "unsigned int": "u32",
    "unsigned long": "u32",
    "long long": "s64",
    "unsigned long long": "u64",
    "double": "f64",
}


def clang(source, *args):
    command = [*CLANG, *args]
    return subprocess.run(
        command, input=source, capture_output=True, text=True, check=True
    ).stdout


class Headers:
    def __init__(self):
        ast = clang(SOURCE, "-fsyntax-only", "-Xclang", "-ast-dump=json")
        self.records, self.typedefs, self.constants = {}, {}, []
        for node in json.loads(ast)["inner"]:
            kind = node["kind"]
            if kind == "RecordDecl" and node.get("completeDefinition"):
                self.records[node["id"]] = node
            elif kind == "EnumDecl":
                names = [n["name"] for n in node["inner"] if "name" in n]
                self.constants += names
            elif kind == "TypedefDecl":
                self.typedefs[node["name"]] = node

    def declaration(self, node):
        """The record or enum a typedef names, or None."""
        for inner in node.get("inner", []):
            if "decl" in inner:
                return inner["decl"]
            if found := self.declaration(inner):
                return found
        return None

    def structs(self):
        for name, node in self.typedefs.items():
            declared = self.declaration(node)
            if (
                re.match(r"(unofficial_)?(napi|node_api)_", name)
                # The same structs once more, with every pointer as a u32.
                and not name.startswith("unofficial_napi_wasm32_")
                and name not in NATIVE_STRUCTS
                and declared
                and declared["id"] in self.records
                and "*" not in node["type"]["qualType"]
            ):
                yield name, self.records[declared["id"]]

    def type(self, ty):
        name = ty["qualType"].removeprefix("const ")
        if array := re.fullmatch(r"(.+?) ?\[(\d+)\]", name):
            element = self.type({"qualType": array[1]})
            return f"{element}[{array[2]}]"
        spelled = ty.get("desugaredQualType", name)
        if "*" in spelled:
            return "ptr"
        if spelled in SCALARS:
            return SCALARS[spelled]
        typedef = self.typedefs[name]
        if self.type_kind(typedef) == "EnumDecl":
            return "u32"
        if self.type_kind(typedef) == "RecordDecl":
            return name
        return self.type(typedef["type"])

    def type_kind(self, typedef):
        return (self.declaration(typedef) or {}).get("kind")

    def fields(self, record):
        """Each field's path and type. A union's members share its offset."""
        unions = {}
        for node in record["inner"]:
            if node["kind"] == "RecordDecl":
                unions[node["loc"].get("offset")] = node
            elif node["kind"] == "FieldDecl":
                if "(unnamed" in node["type"]["qualType"]:
                    (union,) = unions.values()
                    assert union["tagUsed"] == "union", node["name"]
                    for path, ty in self.fields(union):
                        yield f"{node['name']}.{path}", ty
                else:
                    yield node["name"], self.type(node["type"])


def macros():
    names = set()
    for line in clang(SOURCE, "-E", "-dM").splitlines():
        # Macros with parameters and those without a value are no constants.
        define = re.match(
            r"#define ((?:NAPI|NODE_API|UNOFFICIAL|unofficial)_\w+) \S", line
        )
        if define and not define[1].endswith("_VERSION"):
            names.add(define[1])
    if unknown := names - MACROS - OTHER_MACROS:
        sys.exit(f"put these in MACROS or OTHER_MACROS: {', '.join(sorted(unknown))}")
    return sorted(names & MACROS)


def evaluate(expressions):
    """The values clang computes for constant expressions."""
    probe = SOURCE + "".join(
        f"const long long probe_{i} = (long long)({expression});\n"
        for i, expression in enumerate(expressions)
    )
    ir = clang(probe, "-S", "-emit-llvm", "-o", "-")
    values = dict(re.findall(r"@probe_(\d+) = .*?constant i64 (-?\d+)", ir))
    return [int(values[str(i)]) for i in range(len(expressions))]


def header_facts():
    headers = Headers()
    # `..._VERSION` is the newest version a header knows, so it changes.
    names = [n for n in headers.constants if not n.endswith("_VERSION")]
    names = [n for n in names if n not in MOVING] + macros()
    facts = [f"const {n} {v}" for n, v in zip(names, evaluate(names))]

    structs = dict(headers.structs())
    if missing := GROWS - structs.keys():
        sys.exit(f"no such struct: {', '.join(sorted(missing))}")
    for name, record in structs.items():
        fields = list(headers.fields(record))
        size, align, *offsets = evaluate(
            [f"sizeof({name})", f"_Alignof({name})"]
            + [f"__builtin_offsetof({name}, {path})" for path, _ in fields]
        )
        grows = name in GROWS
        header = [(path, ty, at) for (path, ty), at in zip(fields, offsets)][:2]
        sized = header == [("size", "u32", 0), ("version", "u32", 4)]
        if sized != (grows and name not in SIZED_BY_OTHER):
            sys.exit(f"{name}: GROWS must list the structs with a size and version")
        facts.append(f"struct {name} {size} align {align}{' grows' if grows else ''}")
        facts += [
            f"field {name}.{path} {at} {ty}"
            for (path, ty), at in zip(fields, offsets)
        ]
    return facts


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--check", action="store_true", help="fail if the file is stale"
    )
    args = parser.parse_args()
    current = FACTS.read_text().splitlines() if FACTS.exists() else []
    registered = [line for line in current if line.startswith(("import ", "export "))]
    lines = sorted(registered + header_facts())
    if args.check:
        if lines != current:
            sys.exit("abi/napi.txt is stale: run abi/facts.py")
    else:
        FACTS.write_text("".join(f"{line}\n" for line in lines))


if __name__ == "__main__":
    main()
