#!/usr/bin/env bash

VERSION=$(cat ./VERSION)

gzip release/*java*.dll

cd release

for f in *.exe *.dll *.lib; do
  zip $f.zip $f
  rm $f
done

cd ..

gzip release/*.a release/*.so release/*.dylib release/*-darwin release/*-gnu

for f in release/*; do
  gpg --armor --detach-sign $f
done
