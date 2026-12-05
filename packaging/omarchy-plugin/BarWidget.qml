      ColumnLayout {
        visible: root.configOpen
        Layout.fillWidth: true; spacing: Style.space(5)
        TextField { Layout.fillWidth: true; placeholderText: "Device name"; text: root.transferName; onTextChanged: root.transferName = text }
        TextField { Layout.fillWidth: true; placeholderText: "Receive folder"; text: root.receivePath; onTextChanged: root.receivePath = text }
        RowLayout {
          Layout.fillWidth: true; spacing: Style.space(4)
          Button { Layout.fillWidth: true; text: "Everyone"; selected: !root.contactsOnly; onClicked: root.contactsOnly = false }
          Button { Layout.fillWidth: true; text: "Contacts Only"; selected: root.contactsOnly; onClicked: root.contactsOnly = true }
        }
        RowLayout {
          Layout.fillWidth: true; spacing: Style.space(4)
          Button { Layout.fillWidth: true; text: "10 min"; selected: !root.receiveOnce; onClicked: root.receiveOnce = false }
          Button { Layout.fillWidth: true; text: "1 file (Once)"; selected: root.receiveOnce; onClicked: root.receiveOnce = true }
        }
        Text { text: "Defaults: Omarchy • ~/Downloads/Adhoc"; color: Qt.rgba(1,1,1,0.45); font.family: root.font(Style.font.caption); font.pixelSize: Style.font.caption }
      }

      Text { visible: root.peers.length === 0; text: "Find a nearby Apple device to choose a recipient."; color: Qt.rgba(1,1,1,0.55); wrapMode: Text.WordWrap; Layout.fillWidth: true; font.family: root.font(Style.font.caption); font.pixelSize: Style.font.caption }
      ColumnLayout {
        visible: root.pendingTransfer !== null
        Layout.fillWidth: true; spacing: Style.space(5)
        Text {
          text: "Incoming transfer from " + (root.pendingTransfer ? root.pendingTransfer.sender : "Nearby device")
          color: Color.foreground
          font.family: root.font(Style.font.body)
          font.pixelSize: Style.font.body
          font.bold: true
        }
        Text {
          text: root.itemsLabel()
          color: Qt.rgba(1,1,1,0.65)
          elide: Text.ElideRight
          Layout.fillWidth: true
          font.family: root.font(Style.font.caption)
          font.pixelSize: Style.font.caption
        }
        RowLayout {
          Layout.fillWidth: true
          Button {
            text: "Reject"
            enabled: !root.busy
            onClicked: root.decideTransfer("reject")
          }
          Button {
            text: "Approve"
            enabled: !root.busy
            onClicked: root.decideTransfer("approve")
          }
        }
      }
      ColumnLayout {
        visible: root.peers.length > 0; Layout.fillWidth: true; spacing: Style.space(5)
        Repeater {
          model: root.peers
          delegate: Button {
            required property var modelData; required property int index
            text: "≋  " + (modelData.name || modelData.instance || "Nearby device")
            foreground: root.selectedPeer === index ? Color.accent : Color.foreground
            Layout.fillWidth: true
            onClicked: root.selectedPeer = index
          }
        }
      }
      DropArea {
        visible: !root.browseOpen
        Layout.fillWidth: true
        Layout.preferredHeight: Style.space(72)
        onDropped: function(drop) {
          var paths = []
          for (var i = 0; i < drop.urls.length; i++) {
            var value = String(drop.urls[i])
            if (value.indexOf("file://") === 0) value = decodeURIComponent(value.slice(7))
            paths.push(value)
          }
          if (paths.length > 0) root.selectedFiles = paths.join("\n")
          drop.acceptProposedAction()
        }
        Rectangle {
          anchors.fill: parent
          radius: Style.cornerRadius
          color: parent.containsDrag ? Qt.rgba(0.25, 0.55, 0.95, 0.22) : Qt.rgba(1, 1, 1, 0.06)
          border.color: parent.containsDrag ? Color.accent : Qt.rgba(1, 1, 1, 0.16)
          border.width: 1
          ColumnLayout {
            anchors.centerIn: parent
            Text { Layout.alignment: Qt.AlignHCenter; text: "≋"; color: Color.accent; font.pixelSize: Style.font.title }
            Text { Layout.alignment: Qt.AlignHCenter; text: root.selectedFiles.length ? (root.selectedFiles.split("\n").length + " file(s) ready") : "Drop files here to send"; color: Color.foreground; font.family: root.font(Style.font.caption); font.pixelSize: Style.font.caption }
            Button { Layout.alignment: Qt.AlignHCenter; text: "Browse…"; enabled: !root.busy; onClicked: root.openBrowse() }
          }
        }
      }
      ColumnLayout {
        visible: root.browseOpen
        Layout.fillWidth: true
        spacing: Style.space(5)
        RowLayout {
          Layout.fillWidth: true
          Button { text: "↩"; enabled: root.browseStack.length > 0; onClicked: root.upFolder() }
          Text {
            Layout.fillWidth: true
            text: root.browseFolder
            color: Qt.rgba(1, 1, 1, 0.72)
            elide: Text.ElideMiddle
            font.family: root.font(Style.font.caption)
            font.pixelSize: Style.font.caption
          }
          Button { text: "Cancel"; onClicked: root.closeBrowse() }
        }
        ListView {
          Layout.fillWidth: true
          Layout.preferredHeight: Style.space(220)
          clip: true
          model: folderModel
          delegate: Item {
            required property int index
            width: parent ? parent.width : 0
            height: Style.space(28)
            Button {
              anchors.fill: parent
              text: {
                var name = folderModel.get(index, "fileName") || ""
                if (folderModel.isFolder(index)) return name + "  /"
                return name
              }
              foreground: folderModel.isFolder(index) ? Color.accent : Color.foreground
              onClicked: {
                if (folderModel.isFolder(index)) root.enterFolder(folderModel.get(index, "fileName"))
                else root.togglePick(folderModel.get(index, "fileName"))
              }
            }
          }
          ScrollBar.vertical: ScrollBar { policy: ScrollBar.AsNeeded }
        }
        RowLayout {
          Layout.fillWidth: true
          Text { text: root.pickCount() + " file(s) picked"; color: Qt.rgba(1, 1, 1, 0.6); font.family: root.font(Style.font.caption); font.pixelSize: Style.font.caption }
          Button { text: "Add"; enabled: root.pickCount() > 0; Layout.alignment: Qt.AlignRight; onClicked: root.usePicked() }
        }
      }
      TextField { Layout.fillWidth: true; placeholderText: "Or paste an https:// link"; text: root.linkText; onTextChanged: root.linkText = text }
      RowLayout {
        Layout.fillWidth: true
        Button { text: "Send"; enabled: root.canSend && !root.busy; Layout.fillWidth: true; onClicked: root.send() }
        Button { text: "Full window"; enabled: !root.busy; onClicked: { root.popupOpen = false; legacyProc.running = true } }
      }
      Text { visible: root.errorText.length > 0; text: root.errorText; color: Color.urgent; wrapMode: Text.WordWrap; Layout.fillWidth: true; font.family: root.font(Style.font.caption); font.pixelSize: Style.font.caption }
    }
  }

  function itemsLabel() {
    var items = root.pendingTransfer ? (root.pendingTransfer.items || []) : []
    if (items.length > 3) return items.length + " items"
    return items.join(", ")
  }
}
