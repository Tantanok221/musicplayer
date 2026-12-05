#!/usr/bin/env python3
"""Regenerates assets/readings.tsv, the per-character readings search uses.

Usage: scripts/readings.py KANJIDIC2_XML_GZ UNIHAN_READINGS_TXT > assets/readings.tsv

Sources (see assets/READINGS-NOTICE.md for their licences):
- KANJIDIC2 (https://www.edrdg.org/kanjidic/kanjidic2.xml.gz): Japanese on,
  kun and name (nanori) readings, in kana.
- Unihan_Readings.txt from https://www.unicode.org/Public/UCD/latest/ucd/Unihan.zip:
  Mandarin readings (kMandarin), written as toneless pinyin.

Each output line is: character TAB kana readings TAB pinyin readings, with the
readings in each column separated by spaces. Sonora converts kana to romaji
itself, so this file holds source data only.
"""
import gzip
import sys
import unicodedata
import xml.etree.ElementTree as ET


def hiragana(text):
    return "".join(chr(ord(c) - 0x60) if "ァ" <= c <= "ヶ" else c for c in text)


def toneless(pinyin):
    plain = "".join(
        c for c in unicodedata.normalize("NFD", pinyin) if not unicodedata.combining(c)
    )
    return plain.lower()


def main(kanjidic, unihan):
    kana = {}
    for character in ET.parse(gzip.open(kanjidic)).getroot().iter("character"):
        literal = character.findtext("literal")
        readings = kana.setdefault(literal, set())
        for reading in character.iter("reading"):
            if reading.get("r_type") in ("ja_on", "ja_kun"):
                # Only the stem of a kun reading spells the character: 良.い → よ.
                stem = hiragana(reading.text.split(".")[0].strip("-"))
                if stem:
                    readings.add(stem)
        for nanori in character.iter("nanori"):
            readings.add(hiragana(nanori.text))
    pinyin = {}
    with open(unihan, encoding="utf-8") as lines:
        for line in lines:
            if line.startswith("#") or "\tkMandarin\t" not in line:
                continue
            code, _, value = line.rstrip("\n").split("\t")
            pinyin[chr(int(code[2:], 16))] = {toneless(v) for v in value.split()}
    out = sys.stdout
    for character in sorted(set(kana) | set(pinyin)):
        japanese = " ".join(sorted(kana.get(character, ())))
        chinese = " ".join(sorted(pinyin.get(character, ())))
        if japanese or chinese:
            out.write(f"{character}\t{japanese}\t{chinese}\n")


if __name__ == "__main__":
    main(*sys.argv[1:3])
