# SPDX-License-Identifier: MIT
include $(TOPDIR)/rules.mk

PKG_NAME:=minidav
PKG_VERSION:=0.1.0
PKG_RELEASE:=1
PKG_LICENSE:=MIT

include $(INCLUDE_DIR)/package.mk

define Package/minidav
  SECTION:=net
  CATEGORY:=Network
  SUBMENU:=Web Servers/Proxies
  TITLE:=Very small CalDAV and CardDAV server
  USERID:=minidav=5232:minidav=5232
endef

define Package/minidav/description
  Calendar, task and contact sync for phones and computers, in one small
  program without library dependencies.
endef

define Package/minidav/conffiles
/etc/config/minidav
/etc/minidav/users
endef

define Build/Prepare
	mkdir -p $(PKG_BUILD_DIR)
	$(CP) ./src/* $(PKG_BUILD_DIR)/
endef

define Build/Compile
	$(MAKE) -C $(PKG_BUILD_DIR) $(TARGET_CONFIGURE_OPTS) \
		CFLAGS="$(TARGET_CFLAGS)" LDFLAGS="$(TARGET_LDFLAGS)" minidav
endef

define Package/minidav/install
	$(INSTALL_DIR) $(1)/usr/sbin $(1)/etc/config $(1)/etc/init.d $(1)/etc/minidav $(1)/lib/upgrade/keep.d
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/minidav $(1)/usr/sbin/
	$(INSTALL_CONF) ./files/minidav.config $(1)/etc/config/minidav
	$(INSTALL_BIN) ./files/minidav.init $(1)/etc/init.d/minidav
	$(INSTALL_DATA) ./files/minidav.keep $(1)/lib/upgrade/keep.d/minidav
	$(INSTALL_CONF) /dev/null $(1)/etc/minidav/users
endef

$(eval $(call BuildPackage,minidav))
