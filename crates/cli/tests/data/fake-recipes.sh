#!/bin/sh
# Stands in for `archaic-recipes requirements <recipe>`: canned JSON by recipe file name.
[ "$1" = requirements ] || { echo "usage" >&2; exit 2; }
case "$(basename "$2")" in
  transcribe-pages)
    echo '{"recipe":"transcribe-pages","models":{"vllm":{"model":"Qwen/Qwen3-VL-8B-Instruct","min_context":32768}},"services":{"pero":{"concurrency":3},"layout":{"concurrency":1}}}' ;;
  printed-docs)
    echo '{"recipe":"printed-docs","services":{"pero":{"concurrency":1}}}' ;;
  only-qwen)
    echo '{"recipe":"only-qwen","models":{"vllm":{"model":"Qwen/Qwen3-VL-8B-Instruct"}}}' ;;
  broken) echo "recipe is malformed" >&2; exit 3 ;;
  *) echo "unknown recipe" >&2; exit 4 ;;
esac
