# Drives Grammalecte for nml, as JSON lines on stdin and stdout.
#
# Argument: the directory that holds the `grammalecte` package, or "" if Python finds it.
# The first line read is the configuration: {"options": {name: bool}, "rules_off": [id]}.
# Then each line is {"paragraphs": [text]}, answered by {"results": [{"grammar": [...],
# "spelling": [...]}]}, offsets in code points. Errors are {"error": message}.

import json
import sys


def send(value):
    sys.stdout.write(json.dumps(value, ensure_ascii=False) + "\n")
    sys.stdout.flush()


if len(sys.argv) > 1 and sys.argv[1]:
    sys.path.insert(0, sys.argv[1])
try:
    import grammalecte
except Exception as error:
    send({"error": "cannot import Grammalecte: " + str(error)})
    sys.exit(1)

checker = grammalecte.GrammarChecker("fr")
engine = checker.getGCEngine()
speller = checker.getSpellChecker()
send({"ready": engine.version})

configuration = json.loads(sys.stdin.readline() or "{}")
engine.setOptions(configuration.get("options", {}))
for rule in configuration.get("rules_off", []):
    engine.ignoreRule(rule)


def grammar(text):
    return [
        {
            "start": error["nStart"],
            "end": error["nEnd"],
            "rule": error["sRuleId"],
            "type": error["sType"],
            "message": error["sMessage"],
            "suggestions": list(error["aSuggestions"]),
        }
        for error in engine.parse(text, "FR")
    ]


def spelling(text):
    errors = []
    for token in speller.parseParagraph(text):
        suggestions = []
        for group in speller.suggest(token["sValue"]):
            suggestions.extend(group)
        errors.append(
            {
                "start": token["nStart"],
                "end": token["nEnd"],
                "word": token["sValue"],
                "suggestions": suggestions,
            }
        )
    return errors


for line in sys.stdin:
    try:
        paragraphs = json.loads(line)["paragraphs"]
        results = [{"grammar": grammar(p), "spelling": spelling(p)} for p in paragraphs]
        send({"results": results})
    except Exception as error:
        send({"error": str(error)})
