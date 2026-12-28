#!/bin/sh
# Stands in for the process that runs the player script: writes the settings it was given to a
# file beside the link it was started by.
env > "$0.txt"
