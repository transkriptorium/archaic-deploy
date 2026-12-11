# archaic-deploy

Starts, configures and watches the model servers that archaic-recipes need.

Status: early development, nothing is released yet. Licence: PolyForm Noncommercial 1.0.0.

## Hosts

Images are never pulled by archaic-deploy: each host must already have the image of every deployment (`docker pull` it first). A deployment whose image is absent fails to start with "No such image". Containers named like a deployment but not created by archaic-deploy are never replaced.
